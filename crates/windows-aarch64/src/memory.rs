use runtime::memory::{SmcPageProtection, SmcTracker};

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RESET_UNDO: u32 = 0x0100_0000;

pub const fn allocation_affects_committed_pages(allocation_type: u32) -> bool {
    allocation_type & MEM_RESET_UNDO == 0
        && allocation_type & (MEM_COMMIT | MEM_RESERVE) != MEM_RESERVE
}

/// Computes the protection to use while interposing on writes to a code page.
pub fn write_guard(protection: u32) -> Option<u32> {
    const PAGE_GUARD: u32 = 0x100;
    if protection & PAGE_GUARD != 0 {
        return None;
    }
    let access = match protection & 0xff {
        0x04 | 0x08 => 0x02,
        0x40 | 0x80 => 0x20,
        _ => return None,
    };
    Some((protection & !0xff) | access)
}

fn change_protection(
    expected: u32,
    desired: u32,
    query: impl Fn() -> Option<u32>,
    protect: impl Fn(u32) -> Option<u32>,
) -> bool {
    let Some(previous) = protect(desired) else {
        return false;
    };
    if previous == expected {
        return true;
    }
    if previous != desired && query() == Some(desired) {
        let _ = protect(previous);
    }
    false
}

pub fn protect_smc_page(
    query: impl Fn() -> Option<u32>,
    protect: impl Fn(u32) -> Option<u32>,
) -> Option<SmcPageProtection> {
    let original = query()?;
    let guarded = write_guard(original)?;
    change_protection(original, guarded, query, protect)
        .then_some(SmcPageProtection { original, guarded })
}

pub fn restore_smc_page(
    protection: SmcPageProtection,
    query: impl Fn() -> Option<u32>,
    protect: impl Fn(u32) -> Option<u32>,
) -> bool {
    query() == Some(protection.guarded)
        && change_protection(protection.guarded, protection.original, query, protect)
}

pub struct Region {
    pub start: u64,
    pub end: u64,
    pub allocation: u64,
    pub executable: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RegionAttributes {
    pub allocation: u64,
    pub allocation_protection: u32,
    pub state: u32,
    pub kind: u32,
    pub partition: u16,
}

#[derive(Clone, Copy)]
pub struct MemoryRegion {
    pub start: u64,
    pub end: u64,
    pub protection: u32,
    pub attributes: RegionAttributes,
}

pub fn guest_protection_region(
    tracker: &SmcTracker,
    region: MemoryRegion,
    mut query: impl FnMut(u64) -> Option<MemoryRegion>,
) -> Option<(u32, u64)> {
    if region.attributes.state != MEM_COMMIT
        || !tracker.write_guards_in_range(region.start, region.end.saturating_add(1))
    {
        return None;
    }

    let first = query(region.start)?;
    if first.start != region.start
        || first.end <= first.start
        || first.attributes != region.attributes
    {
        return None;
    }
    let (protection, mut end) =
        tracker.guest_protection_run(first.start, first.end, first.protection);
    let mut mapped_end = first.end;
    while end == mapped_end {
        let Some(next) = query(end).filter(|next| {
            next.start == end && next.end > end && next.attributes == first.attributes
        }) else {
            break;
        };
        let (next_protection, next_end) =
            tracker.guest_protection_run(next.start, next.end, next.protection);
        if next_protection != protection {
            break;
        }
        end = next_end;
        mapped_end = next.end;
    }
    Some((protection, end - first.start))
}

/// Queries forward from the allocation base. A query made inside a region
/// reports only the suffix starting at the requested page.
pub fn executable_extent(
    region: Region,
    max_regions: usize,
    mut query: impl FnMut(u64) -> Option<Region>,
) -> (u64, u64) {
    let mut start = region.start;
    let mut end = region.end;
    let mut cursor = region.allocation;
    let mut run_start = cursor;
    if cursor != 0 {
        for _ in 0..max_regions {
            if cursor >= region.start {
                if cursor == region.start {
                    start = run_start;
                }
                break;
            }
            let Some(previous) = query(cursor).filter(|info| {
                info.allocation == region.allocation && info.start == cursor && info.end > cursor
            }) else {
                break;
            };
            if !previous.executable {
                run_start = previous.end;
            }
            if previous.end > region.start {
                if previous.executable {
                    start = run_start;
                }
                break;
            }
            cursor = previous.end;
        }
    }
    for _ in 0..max_regions {
        let Some(next) = query(end).filter(|info| {
            info.allocation == region.allocation
                && info.start == end
                && info.end > end
                && info.executable
        }) else {
            break;
        };
        end = next.end;
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competing_protection_changes_never_become_owned_guards_or_restores() {
        use core::cell::Cell;

        let live = Cell::new(0x40);
        let query = || Some(live.get());
        let protect = |value| Some(live.replace(value));
        let guard = protect_smc_page(query, protect).unwrap_or_else(|| panic!("guard failed"));
        assert_eq!(live.get(), 0x20);
        assert!(restore_smc_page(guard, query, protect));
        assert_eq!(live.get(), 0x40);
        let intercepted = |value| {
            if value == 0x20 {
                live.set(0x102);
            }
            protect(value)
        };
        assert!(protect_smc_page(query, intercepted).is_none());
        assert_eq!(live.get(), 0x102);
        assert!(protect_smc_page(query, protect).is_none());
        live.set(0x20);
        assert!(!restore_smc_page(guard, query, |value| {
            if value == 0x40 {
                live.set(0x02);
            }
            protect(value)
        }));
        assert_eq!(live.get(), 0x02);
    }

    #[test]
    fn allocation_notifications_distinguish_reservation_from_commit_and_reset() {
        const MEM_RESET: u32 = 0x0008_0000;
        const MEM_TOP_DOWN: u32 = 0x0010_0000;
        for (flags, affects_pages) in [
            (MEM_RESERVE, false),
            (MEM_RESERVE | MEM_TOP_DOWN, false),
            (MEM_COMMIT, true),
            (MEM_COMMIT | MEM_RESERVE, true),
            (MEM_COMMIT | MEM_RESERVE | MEM_TOP_DOWN, true),
            (MEM_RESET, true),
            (MEM_RESET_UNDO, false),
            (MEM_RESET_UNDO | MEM_COMMIT, false),
        ] {
            assert_eq!(
                allocation_affects_committed_pages(flags),
                affects_pages,
                "{flags:#x}"
            );
        }
    }

    #[test]
    fn queries_a_uniform_executable_allocation_by_region() {
        let allocation = 0x10_0000;
        let end = allocation + 0x40_0000;
        let first = Region {
            start: end - 0x1000,
            end,
            allocation,
            executable: true,
        };
        let mut queries = 0;
        let extent = executable_extent(first, 65_536, |address| {
            queries += 1;
            (address == allocation).then_some(Region {
                start: allocation,
                end,
                allocation,
                executable: true,
            })
        });
        assert_eq!(extent, (allocation, end));
        assert_eq!(queries, 2);
    }
}
