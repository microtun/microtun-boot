//! Build the bootloader variants and the firmware with cargo. Each variant
//! uses its own target directory under `target/hil-<board dir>/` so switching
//! features does not rebuild others. The board modules cache the results per
//! test process and convert them to their flash format.
//!
//! Each build runs inside the board crate's directory, so the board
//! directory's `.cargo/config.toml` (target, profiles, `[env]`) and its own
//! (runner, bootloader-only `[env]`) apply exactly as for a manual build.
//!
//! `MICROTUN_BOOT_TEST_CARGO_ARGS` adds arguments to every cargo invocation (for
//! example `--offline`). `MICROTUN_BOOT_TEST_PROFILE` selects `release` (default)
//! or `dev`.
//!
//! Cargo's output goes through `eprintln!` like the console echo in
//! [`dut`](crate::dut), so libtest shows it only for a failing test (or live
//! with `--nocapture`) instead of in the middle of the test list.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

use microtun_boot_core::UpgradeMode;

use crate::Board;

/// The repository root (this crate lives in `testing/microtun-boot-hil`).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// `boards/<board dir>/` at the repository root.
pub fn board_dir(board: &Board) -> PathBuf {
    repo_root().join("boards").join(board.dir)
}

/// `target/hil-<board dir>/` at the repository root. Boards that share a
/// directory build the same binaries, so they share these builds too.
pub fn target_root(board: &Board) -> PathBuf {
    repo_root().join(format!("target/hil-{}", board.dir))
}

/// Bootloader build configurations under test.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Variant {
    /// Scratch swap, downgrade prevention, bootstrap (RP2350 uses dev OTP policy).
    SwapScratch,
    Overwrite,
    DirectXip,
    DirectXipRevert,
}

impl Variant {
    pub const COUNT: usize = 4;

    pub fn name(self) -> &'static str {
        match self {
            Variant::SwapScratch => "swap-scratch",
            Variant::Overwrite => "overwrite-only",
            Variant::DirectXip => "direct-xip",
            Variant::DirectXipRevert => "direct-xip-revert",
        }
    }

    pub fn features(self, _board_name: &str) -> String {
        // RP2350's development OTP policy is selected by absence of the
        // `production` feature, not an explicit feature. All boards share
        // the same non-production policy features for these HIL variants.
        let base = "downgrade-prevention,bootstrap";
        match self {
            Variant::SwapScratch => base.into(),
            other => format!("{base},{}", other.name()),
        }
    }

    pub fn mode(self) -> UpgradeMode {
        match self {
            Variant::SwapScratch => UpgradeMode::SwapScratch,
            Variant::Overwrite => UpgradeMode::Overwrite,
            Variant::DirectXip => UpgradeMode::DirectXip { revert: false },
            Variant::DirectXipRevert => UpgradeMode::DirectXip { revert: true },
        }
    }
}

pub struct Bootloader {
    pub elf: Vec<u8>,
    /// ROM-loadable image for flash offset 0x0.
    pub image: Vec<u8>,
}

/// ELF of the board's microtun boot (or QEMU bootloader) built with `variant`'s features.
pub fn build_bootloader(board: &Board, variant: Variant) -> Vec<u8> {
    let binary = "microtun-boot";
    let path = cargo_build(
        board,
        &board_dir(board).join(binary),
        &target_root(board).join(variant.name()),
        &variant.features(board.name),
        &format!("{}-microtun-boot", board.dir),
    );
    std::fs::read(path).unwrap()
}

/// ELF of the board's example firmware with built-in test hooks.
pub fn build_firmware(board: &Board) -> Vec<u8> {
    let path = cargo_build(
        board,
        &board_dir(board).join("firmware"),
        &target_root(board).join("firmware"),
        "",
        &format!("{}-firmware", board.dir),
    );
    std::fs::read(path).unwrap()
}

fn profile() -> String {
    std::env::var("MICROTUN_BOOT_TEST_PROFILE").unwrap_or_else(|_| "release".into())
}

/// Write the development public key under `target/hil-<board dir>/` for the
/// bootloader builds' `MICROTUN_BOOT_PUBKEYS`. Rewritten only when it changes, so
/// the build scripts' `rerun-if-changed` does not force rebuilds.
fn trusted_key_file(board: &Board) -> PathBuf {
    let pem = crate::sign::trusted_public_key().unwrap_or_else(|e| {
        panic!(
            "cannot read the development public key: {e} (create it with `microtun-signer local init --key-id {} --algorithm {}`)",
            microtun_boot_build::FIRMWARE_DEV_KEY_ID,
            microtun_boot_build::FIRMWARE_KEY_ALGORITHM,
        )
    });
    let path = target_root(board).join("trusted-fn-dsa-512.pub.pem");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(pem.as_str()) {
        std::fs::create_dir_all(target_root(board)).unwrap();
        std::fs::write(&path, pem).unwrap();
    }
    path
}

fn cargo_build(
    board: &Board,
    crate_dir: &Path,
    target_dir: &Path,
    features: &str,
    bin: &str,
) -> PathBuf {
    let trusted = trusted_key_file(board);
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(crate_dir)
        .args(["build", "--profile", &profile()])
        .arg("--no-default-features")
        .env("CARGO_TARGET_DIR", target_dir)
        // The host test build's settings must not leak into the target build.
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        // Signing fixtures always use the development key, regardless of shell settings.
        .env("MICROTUN_BOOT_PUBKEYS", trusted);
    if !features.is_empty() {
        cmd.args(["--features", features]);
    }
    if let Ok(extra) = std::env::var("MICROTUN_BOOT_TEST_CARGO_ARGS") {
        cmd.args(extra.split_whitespace());
    }
    eprintln!("[build] {} (features: {features:?})", crate_dir.display());
    let status = run_captured(cmd, "cargo")
        .unwrap_or_else(|e| panic!("cannot run cargo in {}: {e}", crate_dir.display()));
    assert!(status.success(), "building {} failed", crate_dir.display());
    let dir = if profile() == "dev" {
        "debug".into()
    } else {
        profile()
    };
    target_dir.join(board.target).join(dir).join(bin)
}

/// Run `cmd` with its stdout and stderr echoed line by line through
/// `eprintln!`, which libtest captures. A child with inherited stdio writes
/// straight to the terminal, past the capture.
/// Used by Cargo builds and the ESP boot-chain signing.
pub(crate) fn run_captured(mut cmd: Command, label: &str) -> std::io::Result<ExitStatus> {
    let (reader, writer) = std::io::pipe()?;
    cmd.stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let mut child = cmd.spawn()?;
    // `cmd` still holds the write ends; the reader sees EOF only once the
    // child exits and these copies are closed too.
    drop(cmd);
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        eprintln!("[{label}] {}", String::from_utf8_lossy(&line).trim_end());
        line.clear();
    }
    child.wait()
}

#[cfg(test)]
mod tests {
    use super::Variant;

    #[test]
    fn rp2350_hil_uses_dev_otp_policy_without_production_feature() {
        for variant in [
            Variant::SwapScratch,
            Variant::Overwrite,
            Variant::DirectXip,
            Variant::DirectXipRevert,
        ] {
            let features = variant.features("rp2350-pico2");
            assert!(!features.split(',').any(|feature| feature == "production"));
            assert!(features.split(',').any(|feature| feature == "bootstrap"));
            assert!(
                features
                    .split(',')
                    .any(|feature| feature == "downgrade-prevention")
            );
            if variant != Variant::SwapScratch {
                assert!(features.split(',').any(|feature| feature == variant.name()));
            }
            for other in [
                "qemu",
                "esp32-c3-mini-1",
                "esp32-c5-mini-1",
                "esp32-c6-mini-1",
            ] {
                assert!(!variant.features(other).contains("production"));
            }
        }
    }
}
