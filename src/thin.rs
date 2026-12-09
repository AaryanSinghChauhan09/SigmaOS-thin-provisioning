//! LVM/device-mapper thin-provisioning model.
//!
//! Models the dm-thin target: a thin pool (metadata + data devices)
//! handing out thin volumes identified by 24-bit `thin_id`s. Each
//! thin volume maps virtual blocks to physical chunks via a sparse
//! chunk map; unallocated chunks read as zeros; `discard` punches
//! holes. Faithful to the dm-thin on-disk semantics at the model
//! level (not the binary metadata format).

use std::collections::BTreeMap;

/// Pool-level configuration.
#[derive(Debug, Clone)]
pub struct ThinPoolConfig {
    /// Size of the data device in bytes.
    pub data_dev_bytes: u64,
    /// Size of the metadata device in bytes.
    pub metadata_dev_bytes: u64,
    /// Logical block size (typically 512).
    pub block_size: u32,
    /// Chunk size in blocks (power of two; dm-thin default 64 blocks
    /// = 32 KiB at 512B blocks).
    pub chunk_blocks: u32,
    /// Reserved metadata blocks for operations.
    pub reserved_blocks: u64,
}

impl ThinPoolConfig {
    pub fn chunk_bytes(&self) -> u64 {
        self.block_size as u64 * self.chunk_blocks as u64
    }
    /// Total data chunks available.
    pub fn total_chunks(&self) -> u64 {
        self.data_dev_bytes / self.chunk_bytes()
    }
    /// Total thin volumes the pool can track (24-bit thin_id space is
    /// the hard limit; metadata size may reduce it further — modeled
    /// as min of both).
    pub fn max_thin_volumes(&self) -> u64 {
        // each thin volume needs a root + mapping tree; approximate
        // bound by metadata bytes / 4KiB per volume, capped at 2^24-1
        let by_meta = self.metadata_dev_bytes / 4096;
        by_meta.min(0xFF_FFFF)
    }
}

/// Physical state of one allocated chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkState {
    /// Mapped and allocated.
    Allocated,
    /// Discarded (reads as zeros, space reclaimable).
    Discarded,
}

/// One thin volume's sparse mapping: virtual chunk index -> physical
/// chunk index (or None = unallocated → zeros).
#[derive(Debug, Clone)]
pub struct ThinVolume {
    /// 24-bit thin id.
    pub thin_id: u32,
    /// Virtual size in bytes (rounded to chunk boundary).
    pub virtual_size: u64,
    /// virtual chunk idx -> Option<physical chunk idx>
    map: BTreeMapish,
    /// external origin (external origin feature) — virtual origin device offset in chunks.
    pub external_origin_chunks: Option<u64>,
}

// Small ordered map without pulling in std BTreeMap noise — use Vec-backed
// sorted map; chunk counts per volume are modest in this model.
type BTreeMapish = Vec<(u64, Option<u64>)>;

impl ThinVolume {
    fn new(thin_id: u32, virtual_size: u64) -> Self {
        Self {
            thin_id,
            virtual_size,
            map: Vec::new(),
            external_origin_chunks: None,
        }
    }

    /// Virtual chunks this volume spans.
    pub fn virtual_chunks(&self, chunk_bytes: u64) -> u64 {
        self.virtual_size.div_ceil(chunk_bytes)
    }

    /// Resolve a virtual chunk to physical chunk index.
    /// Returns None if unallocated (zero-fill) or external origin.
    pub fn lookup(&self, vchunk: u64) -> Option<u64> {
        match self.map.binary_search_by_key(&vchunk, |(k, _)| *k) {
            Ok(i) => self.map[i].1,
            Err(_) => None,
        }
    }

    fn set_chunk(&mut self, vchunk: u64, phys: Option<u64>) {
        match self.map.binary_search_by_key(&vchunk, |(k, _)| *k) {
            Ok(i) => self.map[i].1 = phys,
            Err(i) => self.map.insert(i, (vchunk, phys)),
        }
    }

    /// Data blocks (chunks) currently allocated to this volume.
    pub fn allocated_chunks(&self) -> usize {
        self.map.iter().filter(|(_, p)| p.is_some()).count()
    }

    /// All (vchunk, phys) allocated pairs.
    pub fn mappings(&self) -> &[(u64, Option<u64>)] {
        &self.map
    }
}

/// The thin pool: config + allocator + volumes.
#[derive(Debug)]
pub struct ThinPool {
    pub config: ThinPoolConfig,
    /// physical chunk idx -> owner thin_id (for shared/CoW accounting)
    owners: Vec<Option<u32>>,
    volumes: BTreeMap<u32, ThinVolume>,
    /// next thin_id to hand out (starts at 1; 0 is invalid).
    next_thin_id: u32,
    /// free-list of physical chunks (LIFO stack like dm-thin allocator).
    free_chunks: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ThinError {
    BadConfig(&'static str),
    PoolFull,
    NoSpace,
    UnknownVolume(u32),
    ThinIdExhausted,
    VirtualOutOfRange { vchunk: u64, max: u64 },
    ChunkNotMapped { vchunk: u64 },
    ChunkAlreadyMapped { vchunk: u64 },
}

impl ThinPool {
    /// Create a pool. Physical chunks all start free.
    pub fn new(config: ThinPoolConfig) -> Result<Self, ThinError> {
        if config.block_size == 0 || !config.chunk_blocks.is_power_of_two() {
            return Err(ThinError::BadConfig(
                "block_size must be nonzero, chunk_blocks power of two",
            ));
        }
        let total = config.total_chunks();
        if total == 0 {
            return Err(ThinError::BadConfig("data device too small for one chunk"));
        }
        let owners = vec![None; total as usize];
        let free_chunks: Vec<u64> = (0..total).rev().collect(); // pop() gives 0,1,2...
        Ok(Self {
            config,
            owners,
            volumes: std::collections::BTreeMap::new(),
            next_thin_id: 1,
            free_chunks,
        })
    }

    pub fn volume(&self, thin_id: u32) -> Option<&ThinVolume> {
        self.volumes.get(&thin_id)
    }
    pub fn volumes(&self) -> impl Iterator<Item = &ThinVolume> {
        self.volumes.values()
    }
    /// Free physical chunks remaining.
    pub fn free_chunks(&self) -> usize {
        self.free_chunks.len()
    }
    /// Physical chunks in use.
    pub fn used_chunks(&self) -> usize {
        self.owners.iter().filter(|o| o.is_some()).count()
    }

    /// Create a thin volume; returns thin_id.
    pub fn create_volume(&mut self, virtual_size: u64) -> Result<u32, ThinError> {
        if self.volumes.len() as u64 >= self.config.max_thin_volumes() {
            return Err(ThinError::ThinIdExhausted);
        }
        let id = self.next_thin_id;
        if id > 0xFF_FFFF {
            return Err(ThinError::ThinIdExhausted);
        }
        self.next_thin_id += 1;
        self.volumes.insert(id, ThinVolume::new(id, virtual_size));
        Ok(id)
    }

    /// Delete a thin volume; frees all its physical chunks.
    pub fn delete_volume(&mut self, thin_id: u32) -> Result<(), ThinError> {
        let vol = self
            .volumes
            .remove(&thin_id)
            .ok_or(ThinError::UnknownVolume(thin_id))?;
        for (_, phys) in vol.mappings() {
            if let Some(p) = phys {
                self.owners[*p as usize] = None;
                self.free_chunks.push(*p);
            }
        }
        Ok(())
    }

    fn alloc_chunk(&mut self, owner: u32) -> Result<u64, ThinError> {
        let p = self.free_chunks.pop().ok_or(ThinError::NoSpace)?;
        self.owners[p as usize] = Some(owner);
        Ok(p)
    }

    fn vchunk_bounds(&self, vol: &ThinVolume, vchunk: u64) -> Result<(), ThinError> {
        let max = vol.virtual_chunks(self.config.chunk_bytes());
        if vchunk >= max {
            return Err(ThinError::VirtualOutOfRange { vchunk, max });
        }
        Ok(())
    }

    /// Allocate a physical chunk for a virtual chunk (zero-filled on
    /// first write). Errors if already mapped.
    pub fn allocate(&mut self, thin_id: u32, vchunk: u64) -> Result<u64, ThinError> {
        let vol = self
            .volumes
            .get(&thin_id)
            .ok_or(ThinError::UnknownVolume(thin_id))?;
        self.vchunk_bounds(vol, vchunk)?;
        if vol.lookup(vchunk).is_some() {
            return Err(ThinError::ChunkAlreadyMapped { vchunk });
        }
        let phys = self.alloc_chunk(thin_id)?;
        self.volumes
            .get_mut(&thin_id)
            .unwrap()
            .set_chunk(vchunk, Some(phys));
        Ok(phys)
    }

    /// Discard a virtual chunk: unmap + free physical chunk.
    /// Idempotent on unallocated chunks (dm-thin semantics).
    pub fn discard(&mut self, thin_id: u32, vchunk: u64) -> Result<(), ThinError> {
        let vol = self
            .volumes
            .get(&thin_id)
            .ok_or(ThinError::UnknownVolume(thin_id))?;
        self.vchunk_bounds(vol, vchunk)?;
        let Some(phys) = vol.lookup(vchunk) else {
            return Ok(());
        };
        self.owners[phys as usize] = None;
        self.free_chunks.push(phys);
        self.volumes
            .get_mut(&thin_id)
            .unwrap()
            .set_chunk(vchunk, None);
        Ok(())
    }

    /// Read resolution: virtual chunk -> physical chunk or None(zeros).
    pub fn resolve(&self, thin_id: u32, vchunk: u64) -> Result<Option<u64>, ThinError> {
        let vol = self
            .volumes
            .get(&thin_id)
            .ok_or(ThinError::UnknownVolume(thin_id))?;
        self.vchunk_bounds(vol, vchunk)?;
        Ok(vol.lookup(vchunk))
    }

    /// Move a virtual chunk to a fresh physical chunk (CoW break /
    /// external-origin promotion). Caller copies block data.
    pub fn remap(&mut self, thin_id: u32, vchunk: u64) -> Result<u64, ThinError> {
        let old = self.resolve(thin_id, vchunk)?;
        let Some(old_phys) = old else {
            // nothing mapped — plain allocate
            return self.allocate(thin_id, vchunk);
        };
        // unmap first so allocate() doesn't see ChunkAlreadyMapped,
        // but stash old phys so we don't free-then-realloc it
        self.volumes
            .get_mut(&thin_id)
            .unwrap()
            .set_chunk(vchunk, None);
        let new_phys = self.alloc_chunk(thin_id)?;
        self.volumes
            .get_mut(&thin_id)
            .unwrap()
            .set_chunk(vchunk, Some(new_phys));
        // free old chunk (may be re-handed-out later, fine)
        self.owners[old_phys as usize] = None;
        self.free_chunks.push(old_phys);
        Ok(new_phys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> ThinPool {
        ThinPool::new(ThinPoolConfig {
            data_dev_bytes: 1 << 20, // 1 MiB
            metadata_dev_bytes: 1 << 16,
            block_size: 512,
            chunk_blocks: 8, // 4 KiB chunks → 256 chunks
            reserved_blocks: 128,
        })
        .unwrap()
    }

    #[test]
    fn creates_and_allocates() {
        let mut p = pool();
        let id = p.create_volume(4 * 4096).unwrap();
        assert_eq!(id, 1);
        let phys = p.allocate(id, 0).unwrap();
        assert_eq!(p.resolve(id, 0).unwrap(), Some(phys));
        assert_eq!(p.used_chunks(), 1);
        assert_eq!(p.free_chunks(), 255);
    }

    #[test]
    fn unallocated_reads_zero() {
        let mut p = pool();
        let id = p.create_volume(4 * 4096).unwrap();
        assert_eq!(p.resolve(id, 3).unwrap(), None);
    }

    #[test]
    fn discard_frees_chunk() {
        let mut p = pool();
        let id = p.create_volume(4 * 4096).unwrap();
        p.allocate(id, 0).unwrap();
        p.allocate(id, 1).unwrap();
        p.discard(id, 0).unwrap();
        assert_eq!(p.resolve(id, 0).unwrap(), None);
        assert_eq!(p.used_chunks(), 1);
        // discard of unallocated is a no-op (idempotent)
        p.discard(id, 2).unwrap();
        assert_eq!(p.used_chunks(), 1);
    }

    #[test]
    fn out_of_range_and_double_alloc() {
        let mut p = pool();
        let id = p.create_volume(4 * 4096).unwrap(); // 1 chunk? 4*4096/4096=4 chunks → vchunks 0..4
        assert!(matches!(
            p.allocate(id, 4),
            Err(ThinError::VirtualOutOfRange { .. })
        ));
        p.allocate(id, 0).unwrap();
        assert!(matches!(
            p.allocate(id, 0),
            Err(ThinError::ChunkAlreadyMapped { .. })
        ));
        assert!(matches!(
            p.allocate(99, 0),
            Err(ThinError::UnknownVolume(99))
        ));
    }

    #[test]
    fn delete_frees_everything() {
        let mut p = pool();
        let id = p.create_volume(8 * 4096).unwrap();
        p.allocate(id, 0).unwrap();
        p.allocate(id, 1).unwrap();
        p.delete_volume(id).unwrap();
        assert_eq!(p.used_chunks(), 0);
        assert_eq!(p.free_chunks(), 256);
        assert!(matches!(p.resolve(id, 0), Err(ThinError::UnknownVolume(_))));
    }

    #[test]
    fn thin_ids_increment() {
        let mut p = pool();
        let a = p.create_volume(4096).unwrap();
        let b = p.create_volume(4096).unwrap();
        assert_eq!((a, b), (1, 2));
    }

    #[test]
    fn pool_exhaustion() {
        // tiny pool: 2 chunks
        let mut p = ThinPool::new(ThinPoolConfig {
            data_dev_bytes: 8192,
            metadata_dev_bytes: 65536,
            block_size: 512,
            chunk_blocks: 8, // 4KiB chunks → 2 chunks
            reserved_blocks: 0,
        })
        .unwrap();
        let id = p.create_volume(8192).unwrap();
        p.allocate(id, 0).unwrap();
        p.allocate(id, 1).unwrap();
        assert!(matches!(
            p.allocate(id, 0),
            Err(ThinError::ChunkAlreadyMapped { .. })
        ));
        // new volume can't allocate
        let id2 = p.create_volume(4096).unwrap();
        assert!(matches!(p.allocate(id2, 0), Err(ThinError::NoSpace)));
    }
}
