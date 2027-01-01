#[cfg(target_vendor = "apple")]
pub mod cloud;
#[cfg(target_os = "macos")]
pub mod dictation;

#[cfg(mobile)]
mod mobile;
#[cfg(mobile)]
pub use mobile::run;
