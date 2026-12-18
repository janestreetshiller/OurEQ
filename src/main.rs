//! Ouros Audio: the Omarchy volume, output, equalizer and playback plugin.

#[cfg(target_os = "linux")]
include!("linux.rs");

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Ouros Audio requires Omarchy on Linux.");
    std::process::exit(1);
}
