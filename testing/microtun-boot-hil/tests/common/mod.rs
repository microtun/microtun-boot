#![allow(dead_code, unused_imports)]
//! Fixtures shared by hardware smoke checks and detailed QEMU scenarios.
//! Exactly one board feature supplies payloads, console strings and layout.

#[cfg(any(
    all(feature = "esp32-c3-mini-1", feature = "esp32-c5-mini-1"),
    all(feature = "esp32-c6-mini-1", feature = "esp32-c3-mini-1"),
    all(feature = "esp32-c6-mini-1", feature = "esp32-c5-mini-1"),
    all(feature = "esp", feature = "rp2350-pico2"),
    all(feature = "esp", feature = "qemu"),
    all(feature = "rp2350-pico2", feature = "qemu"),
))]
compile_error!(
    "the scenario tests run against one board: enable exactly one of `esp32-c3-mini-1`, \
     `esp32-c5-mini-1`, `esp32-c6-mini-1`, `rp2350-pico2`, or `qemu`"
);

#[cfg(feature = "esp")]
mod esp;
#[cfg(feature = "esp")]
pub use esp::*;

#[cfg(feature = "rp2350-pico2")]
mod rp2350;
#[cfg(feature = "rp2350-pico2")]
pub use rp2350::*;

#[cfg(feature = "qemu")]
mod qemu;
#[cfg(feature = "qemu")]
pub use qemu::*;

// libtest runs tests in parallel by default. A physical fixture can only
// execute one scenario at a time, while QEMU remains fully parallel.
// This lock covers the entire scenario (including fixture preparation), rather
// than just the interval when a DUT connection is open.
//
// Every physical scenario starts here, so this also tells the harness where
// Cargo put the flash worker.
#[cfg(any(feature = "esp", feature = "rp2350-pico2"))]
pub fn lock_physical_board() -> std::sync::MutexGuard<'static, ()> {
    microtun_boot_hil::dut::set_flash_worker(env!("CARGO_BIN_EXE_microtun-boot-flash"));
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A failed test may poison the mutex, but subsequent tests can still
    // restore the board from their own freshly constructed flash fixture.
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Keep representative checks identical between physical boards and QEMU.
pub mod checks;
