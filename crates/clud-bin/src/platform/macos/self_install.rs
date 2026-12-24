//! macOS half of `crate::self_install::transaction`.

use crate::self_install::catalog::{Arch, GnuEligibility};

pub use super::super::unix::self_install::*;

/// Linux GNU-build eligibility is never verified on macOS.
pub fn gnu_eligibility(_arch: Arch) -> GnuEligibility {
    GnuEligibility::Unverified
}
