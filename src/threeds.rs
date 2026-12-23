//! The 3DS save set (#393): one relay game per 3DS title, shared by the console app (#341) and
//! the Azahar-Universal fork. The contract in words is `docs/3ds-layouts.md`; `layout` is that
//! contract in code, pure, with no file access. `tie` is the route's one conflict rule (first sync
//! and a tie to the service's copy, else newest wins), which every 3DS client calls. `cia` reads
//! the embedded TMD title id from the start of a CIA (#729, #778), and `pack` cuts one CIA into
//! pieces a cloud and the console can handle and writes `install.json` (#724, #778). `emulator`
//! finds desktop Azahar and says whether it runs, and `desktop` stages a title's save set from
//! its SD card and applies a pulled one (#397).

pub mod cia;
pub mod desktop;
pub mod emulator;
pub mod layout;
pub mod pack;
pub mod tie;
