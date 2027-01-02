//! The shared in-process test doubles. Test-only by charter: every
//! service crate's `[dev-dependencies]` rides this, nothing else does.

pub mod fake_redis;
