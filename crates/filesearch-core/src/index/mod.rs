// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! The in-memory volume index: entry storage, the FRN map, USN apply rules,
//! path reconstruction, and hard-link reconciliation.
//!
//! `store` holds the mechanical primitives (name arena, struct-of-arrays entry
//! table, FRN map) and is crate-private, since reaching them directly bypasses
//! every invariant the policy layer maintains; [`volume`] holds that policy
//! ([`VolumeIndex`]). See `volume` for the invariants (O(1) directory rename,
//! idempotent apply, orphan placeholders, slot-reuse safety).

// `pub(crate)`, not `pub`: the doc above designates `volume` as the policy layer
// over these primitives, and `NameArena::kill` / `EntryTable::set_parent` reach
// past every invariant it maintains. Not `mod`, which query::engine's tests
// (not a descendant of `index`) would fail to reach. The `pub use` below keeps
// the three types that are genuinely part of the index's vocabulary public.
pub mod columns;
mod multi;
pub(crate) mod store;
pub mod volume;

pub use columns::{Column, Columns};
pub use multi::IndexStore;
pub(crate) use store::NameId;
pub use store::{ColumnValues, ComponentBytes, EntryFlags, FrnMap, NamePool, NameRef};
pub use volume::{
    Anomaly, ApplyOutcome, ColumnSwitch, CompactPlan, EntryView, FolderSizePlan, IndexMemory,
    IndexStats, LinkTarget, NTFS_ROOT_FRN, NameMergePlan, PathStatus, Room, RoomPlan, StatInfo,
    VolumeIndex, WtfName,
};

#[cfg(test)]
mod tests;
