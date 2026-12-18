//! vContext server library surface: the pieces of the binary that are
//! reusable (and testable) without the HTTP stack. The sync engine owns
//! its own transactions through `Services`, so it lives here; handlers,
//! auth and DTOs stay bin-private in `main.rs`'s modules.

pub mod sync;
