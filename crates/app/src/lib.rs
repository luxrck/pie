//! The host owns the connection. Native integrations are compiled only for
//! their target and share the host's command dispatcher.
#[cfg(desktop)]
mod desktop;
#[cfg(desktop)]
mod dive;
#[cfg(mobile)]
mod mobile;

#[cfg(desktop)]
pub use desktop::run;
#[cfg(mobile)]
pub use mobile::run;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(mobile)]
#[cfg_attr(target_os = "android", path = "android/mod.rs")]
#[cfg_attr(target_os = "ios", path = "ios/mod.rs")]
mod platform;
#[cfg(target_os = "macos")]
pub use macos::dictation;
#[cfg(windows)]
mod windows;
