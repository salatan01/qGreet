//! The frosted-glass card (`docs/ARCHITECTURE.md` section 5): layout, text
//! atlas and the glass shader plumbing. `theme` is the only place UI constants
//! live; the owner tunes the look there.

pub(crate) mod animation;
pub(crate) mod card;
pub(crate) mod prewarm;
pub(crate) mod text;
pub(crate) mod theme;
pub(crate) mod title;
