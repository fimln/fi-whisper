mod app;
mod audio;
mod cloud;
mod config;
mod controller;
#[cfg(feature = "local")]
mod download;
mod focus;
mod theme;
mod transcribe;
mod windows;

pub use app::run;
