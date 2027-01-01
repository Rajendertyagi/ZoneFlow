//! Exclusive window ownership registry enforcing isolation between docking and tiling (Layer 1).

use std::collections::{HashMap, HashSet};

/// Typed ownership key distinguishing companion slots from shared `MakeRoom` anchor groups.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DockOwnerKey {
    Slot(String),
    AnchorGroup(String),
}

impl DockOwnerKey {
    pub fn id(&self) -> &str {
        match self {
            Self::Slot(id) | Self::AnchorGroup(id) => id.as_str(),
        }
    }

    pub fn is_anchor_group(&self) -> bool {
        matches!(self, Self::AnchorGroup(_))
    }
}

/// Exclusive ownership state of a top-level window HWND.
///
/// Both `Docked` companion windows and `ManagedTarget` (`MakeRoom` anchor) windows
/// are protected from tiling, auto-snap, snap-assist, and zone-cycling operations.
/// `Observe` anchors are tracked for WinEvent hooks only and are never claimed here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowOwner {
    Unmanaged,
    Tiled,
    Docked { slot_id: String, tentative: bool },
    ManagedTarget { anchor_id: String, tentative: bool },
}

impl WindowOwner {
    /// Whether this owner prevents tiling / auto-snap / snap-assist from touching the window.
    pub fn is_dock_protected(&self) -> bool {
        matches!(self, Self::Docked { .. } | Self::ManagedTarget { .. })
    }

    /// Typed owner key if dock-protected.
    pub fn owner_key(&self) -> Option<DockOwnerKey> {
        match self {
            Self::Docked { slot_id, .. } => Some(DockOwnerKey::Slot(slot_id.clone())),
            Self::ManagedTarget { anchor_id, .. } => {
                Some(DockOwnerKey::AnchorGroup(anchor_id.clone()))
            }
            Self::Unmanaged | Self::Tiled => None,
        }
    }

    /// Slot ID owning this window if it is a `Docked` companion.
    pub fn slot_id(&self) -> Option<&str> {
        match self {
            Self::Docked { slot_id, .. } => Some(slot_id.as_str()),
            Self::ManagedTarget { .. } | Self::Unmanaged | Self::Tiled => None,
        }
    }

    /// Anchor group ID owning this window if it is a `MakeRoom` `ManagedTarget`.
    pub fn anchor_id(&self) -> Option<&str> {
        match self {
            Self::ManagedTarget { anchor_id, .. } => Some(anchor_id.as_str()),
            Self::Docked { .. } | Self::Unmanaged | Self::Tiled => None,
        }
    }
}

/// Authoritative registry enforcing exclusive window ownership between
/// docking (both docked companion windows and Make-Room targets) and tiling.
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

    fn check_claim_conflict(&self, hwnd: isize, key: &DockOwnerKey) -> Result<(), String> {
        if let Some(existing) = self.owners.get(&hwnd) {
            match (existing, key) {
                (WindowOwner::Docked { slot_id, .. }, DockOwnerKey::Slot(req_slot)) => {
                    if slot_id != req_slot {
                        return Err(slot_id.clone());
                    }
                }
                (WindowOwner::Docked { slot_id, .. }, DockOwnerKey::AnchorGroup(req_anchor)) => {
                    if slot_id == req_anchor {
                        return Err(format!("{slot_id}:role_conflict"));
                    }
                    return Err(slot_id.clone());
                }
                (
                    WindowOwner::ManagedTarget { anchor_id, .. },
                    DockOwnerKey::AnchorGroup(req_anchor),
                ) => {
                    if anchor_id != req_anchor {
                        return Err(anchor_id.clone());
                    }
                }
                (WindowOwner::ManagedTarget { anchor_id, .. }, DockOwnerKey::Slot(req_slot)) => {
                    if anchor_id == req_slot {
                        return Err(format!("{anchor_id}:role_conflict"));
                    }
                    return Err(anchor_id.clone());
                }
                (WindowOwner::Unmanaged | WindowOwner::Tiled, _) => {}
            }
        }
        Ok(())
    }

    /// Claim tentative ownership for a typed [`DockOwnerKey`].
    ///
    /// Rejects if another slot or anchor group already owns `hwnd`, OR if `hwnd`
    /// is already owned in a different role (`Docked` vs `ManagedTarget`).
    pub fn claim_tentative_owner(&mut self, hwnd: isize, key: DockOwnerKey) -> Result<(), String> {
        self.check_claim_conflict(hwnd, &key)?;
        let preserve_tentative = match (self.owners.get(&hwnd), &key) {
            (
                Some(WindowOwner::Docked {
                    slot_id, tentative, ..
                }),
                DockOwnerKey::Slot(req_slot),
            ) if slot_id == req_slot => *tentative,
            (
                Some(WindowOwner::ManagedTarget {
                    anchor_id,
                    tentative,
                    ..
                }),
                DockOwnerKey::AnchorGroup(req_anchor),
            ) if anchor_id == req_anchor => *tentative,
            _ => true,
        };
        let owner = match key {
            DockOwnerKey::Slot(slot_id) => WindowOwner::Docked {
                slot_id,
                tentative: preserve_tentative,
            },
            DockOwnerKey::AnchorGroup(anchor_id) => WindowOwner::ManagedTarget {
                anchor_id,
                tentative: preserve_tentative,
            },
        };
        self.owners.insert(hwnd, owner);
        if self.protected_cache.insert(hwnd) {
            self.dirty = true;
        }
        Ok(())
    }

    /// Atomically acquire tentative ownership for every `(hwnd, owner_key)` in a group.
    ///
    /// Validates all entries first (including rejecting duplicate HWNDs within the
    /// same batch so a window can never be both a companion and an anchor target).
    /// On any conflict, zero claims are mutated and the prior registry state is preserved.
    pub fn claim_group_atomic(&mut self, claims: &[(isize, DockOwnerKey)]) -> Result<(), String> {
        let mut batch_seen: HashMap<isize, &DockOwnerKey> = HashMap::with_capacity(claims.len());
        for (hwnd, key) in claims {
            if let Some(prev_key) = batch_seen.insert(*hwnd, key) {
                if prev_key != key {
                    return Err(format!("{}:role_conflict", prev_key.id()));
                }
            }
            self.check_claim_conflict(*hwnd, key)?;
        }
        for (hwnd, key) in claims {
            let _ = self.claim_tentative_owner(*hwnd, key.clone());
        }
        Ok(())
    }

    /// Compatibility wrapper for Stage 1 callers passing `(hwnd, id, as_target)`.
    pub fn claim_tentative(
        &mut self,
        hwnd: isize,
        id: &str,
        as_target: bool,
    ) -> Result<(), String> {
        let key = if as_target {
            DockOwnerKey::AnchorGroup(id.to_string())
        } else {
            DockOwnerKey::Slot(id.to_string())
        };
        self.claim_tentative_owner(hwnd, key)
    }

    /// Commit all tentative claims belonging to `owner`.
    pub fn commit_owner(&mut self, owner_key: &DockOwnerKey) {
        for owner in self.owners.values_mut() {
            match (owner, owner_key) {
                (WindowOwner::Docked { slot_id, tentative }, DockOwnerKey::Slot(id))
                    if slot_id == id =>
                {
                    *tentative = false;
                }
                (
                    WindowOwner::ManagedTarget {
                        anchor_id,
                        tentative,
                    },
                    DockOwnerKey::AnchorGroup(id),
                ) if anchor_id == id => {
                    *tentative = false;
                }
                _ => {}
            }
        }
    }

    /// Commit all tentative companion claims belonging to `slot_id`.
    pub fn commit_slot(&mut self, slot_id: &str) {
        self.commit_owner(&DockOwnerKey::Slot(slot_id.to_string()));
    }

    /// Commit all tentative `MakeRoom` target claims belonging to `anchor_id`.
    pub fn commit_anchor(&mut self, anchor_id: &str) {
        self.commit_owner(&DockOwnerKey::AnchorGroup(anchor_id.to_string()));
    }

    /// Release all ownership entries belonging to `owner_key`.
    pub fn release_owner(&mut self, owner_key: &DockOwnerKey) {
        let mut removed_any = false;
        self.owners.retain(|&hwnd, owner| {
            let matches = match (owner, owner_key) {
                (WindowOwner::Docked { slot_id, .. }, DockOwnerKey::Slot(id)) => slot_id == id,
                (WindowOwner::ManagedTarget { anchor_id, .. }, DockOwnerKey::AnchorGroup(id)) => {
                    anchor_id == id
                }
                _ => false,
            };
            if matches {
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

    /// Release all companion ownership entries for `slot_id`.
    pub fn release_slot(&mut self, slot_id: &str) {
        self.release_owner(&DockOwnerKey::Slot(slot_id.to_string()));
    }

    /// Release all `MakeRoom` target ownership entries for `anchor_id`.
    pub fn release_anchor(&mut self, anchor_id: &str) {
        self.release_owner(&DockOwnerKey::AnchorGroup(anchor_id.to_string()));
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
