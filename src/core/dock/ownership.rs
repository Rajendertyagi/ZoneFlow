//! Exclusive window ownership registry enforcing isolation between docking and tiling (Layer 1).

use std::collections::{HashMap, HashSet};

/// Exclusive ownership state of a top-level window HWND.
///
/// Both `Docked` windows and `ManagedTarget` (Make-Room) windows are protected
/// from tiling, auto-snap, snap-assist, and zone-cycling operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowOwner {
    Unmanaged,
    Tiled,
    Docked { slot_id: String, tentative: bool },
    ManagedTarget { slot_id: String, tentative: bool },
}

impl WindowOwner {
    /// Whether this owner prevents tiling / auto-snap / snap-assist from touching the window.
    pub fn is_dock_protected(&self) -> bool {
        matches!(self, Self::Docked { .. } | Self::ManagedTarget { .. })
    }

    /// Slot ID owning this window, if dock-protected.
    pub fn slot_id(&self) -> Option<&str> {
        match self {
            Self::Docked { slot_id, .. } | Self::ManagedTarget { slot_id, .. } => {
                Some(slot_id.as_str())
            }
            Self::Unmanaged | Self::Tiled => None,
        }
    }
}

/// Authoritative registry enforcing exclusive window ownership between
/// docking (both docked windows and Make-Room targets) and tiling.
#[derive(Clone, Debug, Default)]
pub struct DockOwnershipRegistry {
    owners: HashMap<isize, WindowOwner>,
    /// Cached set of dock-protected HWNDs (`Docked` and `ManagedTarget`) so
    /// hot tiling/snap/hotkey checks read `&HashSet<isize>` in O(1) without
    /// rebuilding a set on every command.
    protected_cache: HashSet<isize>,
    /// Set whenever `protected_cache` changes so the worker can mirror updates
    /// to the native thread only when needed.
    dirty: bool,
}

impl DockOwnershipRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn owner(&self, hwnd: isize) -> WindowOwner {
        self.owners
            .get(&hwnd)
            .cloned()
            .unwrap_or(WindowOwner::Unmanaged)
    }

    pub fn is_dock_protected(&self, hwnd: isize) -> bool {
        self.protected_cache.contains(&hwnd)
    }

    /// Borrowed set of all HWNDs currently protected by docking (both `Docked`
    /// and `ManagedTarget`, including tentative in-flight transactions).
    pub fn protected_hwnds(&self) -> &HashSet<isize> {
        &self.protected_cache
    }

    /// Whether the protected HWND set changed since the last [`Self::mark_synced`].
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_synced(&mut self) {
        self.dirty = false;
    }

    /// Claim tentative ownership for `slot_id`.
    ///
    /// Rejects if another dock slot already owns `hwnd`, OR if the same slot
    /// already owns `hwnd` in a different role (`Docked` vs `ManagedTarget`) —
    /// a single window can never be both a docked window and a Make-Room target.
    pub fn claim_tentative(
        &mut self,
        hwnd: isize,
        slot_id: &str,
        as_target: bool,
    ) -> Result<(), String> {
        if let Some(existing) = self.owners.get(&hwnd) {
            match existing {
                WindowOwner::Docked {
                    slot_id: existing_slot,
                    ..
                } => {
                    if existing_slot != slot_id {
                        return Err(existing_slot.clone());
                    }
                    if as_target {
                        return Err(format!("{slot_id}:role_conflict"));
                    }
                }
                WindowOwner::ManagedTarget {
                    slot_id: existing_slot,
                    ..
                } => {
                    if existing_slot != slot_id {
                        return Err(existing_slot.clone());
                    }
                    if !as_target {
                        return Err(format!("{slot_id}:role_conflict"));
                    }
                }
                WindowOwner::Unmanaged | WindowOwner::Tiled => {}
            }
        }
        let owner = if as_target {
            WindowOwner::ManagedTarget {
                slot_id: slot_id.to_string(),
                tentative: true,
            }
        } else {
            WindowOwner::Docked {
                slot_id: slot_id.to_string(),
                tentative: true,
            }
        };
        self.owners.insert(hwnd, owner);
        if self.protected_cache.insert(hwnd) {
            self.dirty = true;
        }
        Ok(())
    }

    /// Commit all tentative claims belonging to `slot_id`.
    pub fn commit_slot(&mut self, slot_id: &str) {
        for owner in self.owners.values_mut() {
            match owner {
                WindowOwner::Docked {
                    slot_id: id,
                    tentative,
                }
                | WindowOwner::ManagedTarget {
                    slot_id: id,
                    tentative,
                } if id == slot_id => {
                    *tentative = false;
                }
                _ => {}
            }
        }
    }

    /// Release all ownership entries (both docked and managed target) for `slot_id`.
    pub fn release_slot(&mut self, slot_id: &str) {
        let mut removed_any = false;
        self.owners.retain(|&hwnd, owner| {
            if owner.slot_id() == Some(slot_id) {
                if self.protected_cache.remove(&hwnd) {
                    removed_any = true;
                }
                false
            } else {
                true
            }
        });
        if removed_any {
            self.dirty = true;
        }
    }

    /// Release a single HWND's ownership entry.
    pub fn release_hwnd(&mut self, hwnd: isize) {
        self.owners.remove(&hwnd);
        if self.protected_cache.remove(&hwnd) {
            self.dirty = true;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }
}
