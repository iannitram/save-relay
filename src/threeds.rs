//! The 3DS save set (#393): one relay game per 3DS title, shared by the console app (#341) and
//! the Azahar-Universal fork. The contract in words is `docs/3ds-layouts.md`; `layout` is that
//! contract in code, pure, with no file access. `tie` is the route's one conflict rule (first sync
//! and a tie to the service's copy, else newest wins), which every 3DS client calls. `pack` cuts
//! one CIA into pieces a cloud and the console can handle and writes `install.json` (#724).

pub mod layout;
pub mod pack;
pub mod tie;
