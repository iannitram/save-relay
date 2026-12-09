//! The 3DS save set (#393): one relay game per 3DS title, shared by the console app (#341) and
//! the Azahar-Universal fork. The contract in words is `docs/3ds-layouts.md`; `layout` is that
//! contract in code, pure, with no file access. `tie` is the route's one conflict rule (first sync
//! and a tie to the service's copy, else newest wins), which every 3DS client calls.

pub mod layout;
pub mod tie;
