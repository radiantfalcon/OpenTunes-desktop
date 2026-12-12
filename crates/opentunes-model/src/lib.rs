//! Shared domain models, clean-room provider traits, identity lock constants, and formatting helpers.

pub mod error;
pub mod formatting;
pub mod identity;
pub mod models;
pub mod traits;

pub use error::{AppError, AppResult};
pub use models::*;
pub use traits::*;
