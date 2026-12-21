use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};

pub const MIN_WORK_BLOCK_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB

fn default_min_block_bytes() -> u64 {
    MIN_WORK_BLOCK_BYTES
}

/// Half-open byte interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteInterval {
    pub start: u64,
    pub end: u64,
}

impl ByteInterval {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentLease {
    pub segment_id: u32,
    pub generation: u64,
    pub start: u64,
    pub committed_offset: u64,
    pub end: u64,
    pub active_worker: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentPlanner {
    pub total_bytes: u64,
    pub max_connections: u8,
    pub next_generation: u64,
    #[serde(default = "default_min_block_bytes")]
    pub min_block_bytes: u64,
    pub segments: Vec<SegmentLease>,
}

impl SegmentPlanner {
    pub fn new(total_bytes: u64, max_connections: u8) -> Self {
        Self::with_min_block(total_bytes, max_connections, MIN_WORK_BLOCK_BYTES)
    }

    pub fn with_min_block(total_bytes: u64, max_connections: u8, min_block_bytes: u64) -> Self {
        let min_block = min_block_bytes.max(1);
        let conns = max_connections.clamp(1, 16) as u64;
        let ideal_segments = if total_bytes < min_block {
            1
        } else {
            (total_bytes / min_block).clamp(1, conns)
        };
        let chunk = total_bytes / ideal_segments;
        let mut segments = Vec::with_capacity(ideal_segments as usize);
        let mut cursor = 0;
        for idx in 0..ideal_segments {
            let end = if idx + 1 == ideal_segments {
                total_bytes
            } else {
                cursor + chunk
            };
            segments.push(SegmentLease {
                segment_id: idx as u32,
                generation: 1,
                start: cursor,
                committed_offset: cursor,
                end,
                active_worker: None,
            });
            cursor = end;
        }
        Self {
            total_bytes,
            max_connections,
            next_generation: 2,
            min_block_bytes: min_block,
            segments,
        }
    }

    /// Rebuilds a resume plan from already-persisted `synced` byte intervals without re-downloading
    /// committed data, splitting remaining gaps across up to `max_connections` segments.
    pub fn from_synced_intervals(
        total_bytes: u64,
        max_connections: u8,
        min_block_bytes: u64,
        synced: &[ByteInterval],
    ) -> Self {
        let min_block = min_block_bytes.max(1);
        let conns = max_connections.clamp(1, 16) as usize;
        if total_bytes == 0 {
            return Self::with_min_block(0, max_connections, min_block);
        }

        // Normalize and merge overlapping/adjacent synced intervals
        let mut sorted: Vec<ByteInterval> = synced
            .iter()
            .filter_map(|iv| {
                let s = iv.start.min(total_bytes);
                let e = iv.end.min(total_bytes);
                if s < e {
                    Some(ByteInterval { start: s, end: e })
                } else {
                    None
                }
            })
            .collect();
        sorted.sort_by_key(|iv| iv.start);

        let mut merged: Vec<ByteInterval> = Vec::new();
        for iv in sorted {
            if let Some(last) = merged.last_mut() {
                if iv.start <= last.end {
                    last.end = last.end.max(iv.end);
                    continue;
                }
            }
            merged.push(iv);
        }

        if merged.is_empty() {
            return Self::with_min_block(total_bytes, max_connections, min_block);
        }

        let mut gaps: Vec<ByteInterval> = Vec::new();
        let mut cursor = 0u64;
        for iv in &merged {
            if iv.start > cursor {
                gaps.push(ByteInterval {
                    start: cursor,
                    end: iv.start,
                });
            }
            cursor = iv.end;
        }
        if cursor < total_bytes {
            gaps.push(ByteInterval {
                start: cursor,
                end: total_bytes,
            });
        }

        let mut segments: Vec<SegmentLease> = Vec::new();
        for iv in &merged {
            segments.push(SegmentLease {
                segment_id: 0,
                generation: 1,
                start: iv.start,
                committed_offset: iv.end,
                end: iv.end,
                active_worker: None,
            });
        }

        let total_gap: u64 = gaps.iter().map(|g| g.len()).sum();
        for gap in gaps {
            let gap_len = gap.len();
            if gap_len == 0 {
                continue;
            }
            let proportional = ((gap_len as u128 * conns as u128) / total_gap.max(1) as u128) as u64;
            let max_by_block = (gap_len / min_block).max(1);
            let parts = proportional.clamp(1, conns as u64).min(max_by_block).max(1);
            let chunk = gap_len / parts;
            let mut pos = gap.start;
            for i in 0..parts {
                let end = if i + 1 == parts { gap.end } else { pos + chunk };
                segments.push(SegmentLease {
                    segment_id: 0,
                    generation: 1,
                    start: pos,
                    committed_offset: pos,
                    end,
                    active_worker: None,
                });
                pos = end;
            }
        }

        segments.sort_by_key(|s| s.start);
        for (idx, seg) in segments.iter_mut().enumerate() {
            seg.segment_id = idx as u32;
        }

        Self {
            total_bytes,
            max_connections,
            next_generation: 2,
            min_block_bytes: min_block,
            segments,
        }
    }

    /// Commits bytes for a segment only if `generation` matches the current lease generation.
    pub fn commit_progress(&mut self, segment_id: u32, generation: u64, new_offset: u64) -> Result<(), ErrorDetail> {
        let seg = self.segments.iter_mut().find(|s| s.segment_id == segment_id).ok_or_else(|| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Unknown segment_id".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;
        if seg.generation != generation {
            return Err(ErrorDetail {
                code: ErrorCode::RevisionConflict,
                message: format!("Stale worker generation {} (current {})", generation, seg.generation),
                retryable: false,
                retry_after_ms: None,
            });
        }
        if new_offset < seg.committed_offset || new_offset > seg.end {
            return Err(ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: "Invalid segment offset progression".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        seg.committed_offset = new_offset;
        if seg.committed_offset == seg.end {
            seg.active_worker = None;
        }
        Ok(())
    }

    /// Leases the next incomplete unassigned segment, or dynamically splits the largest remaining tail.
    pub fn next_unassigned_segment(&mut self, worker_id: &str) -> Option<SegmentLease> {
        if let Some(seg) = self
            .segments
            .iter_mut()
            .find(|s| s.committed_offset < s.end && s.active_worker.is_none())
        {
            seg.active_worker = Some(worker_id.to_string());
            return Some(seg.clone());
        }
        self.split_largest_tail_with_min(worker_id.to_string(), self.min_block_bytes)
    }

    pub fn release_worker(&mut self, segment_id: u32, worker_id: &str) {
        if let Some(seg) = self.segments.iter_mut().find(|s| s.segment_id == segment_id) {
            if seg.active_worker.as_deref() == Some(worker_id) {
                seg.active_worker = None;
            }
        }
    }

    pub fn segment_bounds(&self, segment_id: u32) -> Option<(u64, u64, u64)> {
        self.segments
            .iter()
            .find(|s| s.segment_id == segment_id)
            .map(|s| (s.generation, s.committed_offset, s.end))
    }

    pub fn total_committed_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.committed_offset.saturating_sub(s.start))
            .sum()
    }

    pub fn has_committed_nonzero_segments(&self) -> bool {
        self.segments.iter().any(|s| s.committed_offset > 0)
    }

    /// Dynamically splits the largest remaining uncommitted tail if >= 2 * MIN_WORK_BLOCK_BYTES.
    /// Increments the generation of the split segment to fence off stale writes beyond the new end.
    pub fn split_largest_tail(&mut self, new_worker_id: String) -> Option<SegmentLease> {
        self.split_largest_tail_with_min(new_worker_id, self.min_block_bytes)
    }

    pub fn split_largest_tail_with_min(
        &mut self,
        new_worker_id: String,
        min_block: u64,
    ) -> Option<SegmentLease> {
        let (best_idx, remaining) = self
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.end.saturating_sub(s.committed_offset)))
            .max_by_key(|(_, rem)| *rem)?;

        if remaining < min_block.saturating_mul(2) {
            return None;
        }
        let new_seg_id = self.segments.len() as u32;
        let generation = self.next_generation;
        self.next_generation += 2;

        let seg = &mut self.segments[best_idx];
        let mid = seg.committed_offset + remaining / 2;
        let old_end = seg.end;
        seg.end = mid;
        seg.generation = generation;

        let new_lease = SegmentLease {
            segment_id: new_seg_id,
            generation: generation + 1,
            start: mid,
            committed_offset: mid,
            end: old_end,
            active_worker: Some(new_worker_id),
        };
        self.segments.push(new_lease.clone());
        Some(new_lease)
    }

    /// Verifies that committed intervals cover `[0, total_bytes)` with zero gaps and zero overlaps.
    pub fn verify_complete_coverage(&self) -> Result<(), ErrorDetail> {
        let mut intervals: Vec<ByteInterval> = self
            .segments
            .iter()
            .map(|s| ByteInterval {
                start: s.start,
                end: s.committed_offset,
            })
            .collect();
        intervals.sort_by_key(|i| i.start);
        let mut cursor = 0u64;
        for iv in intervals {
            if iv.start != cursor {
                return Err(ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("Segment gap or overlap detected at offset {} vs {}", cursor, iv.start),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            cursor = iv.end;
        }
        if cursor != self.total_bytes {
            return Err(ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Incomplete coverage: committed {} of {} bytes", cursor, self.total_bytes),
                retryable: true,
                retry_after_ms: None,
            });
        }
        Ok(())
    }
}
