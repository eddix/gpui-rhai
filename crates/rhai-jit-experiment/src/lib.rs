//! A bounded native tier for scalar Grain functions on `AArch64`.

#[cfg(target_arch = "aarch64")]
pub mod adaptive;
#[cfg(any(feature = "gpui-adapter", feature = "gpui-adapter-fast"))]
pub mod gpui;
#[cfg(target_arch = "aarch64")]
mod jit_aarch64;
#[cfg(target_arch = "aarch64")]
mod typed;
