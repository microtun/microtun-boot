//! Upstream imgtool image assembly, signed through microtun-signer (local
//! development keys or a signer service) with an `fn-dsa-512-prov` key,
//! followed by validation.
//!
//! imgtool knows nothing of FN-DSA. It builds the header, body, protected
//! TLVs, `SHA256` TLV and (with `--pad`) the trailer, unsigned. The digest
//! is checked against the `SHA256` TLV, signed by microtun-signer, and the
//! `KEYHASH` and [`FN_DSA_512_EXP_SIG`] TLVs are appended here.
use super::{
    bytes, half,
    signer::{FIRMWARE_DEV_KEY, Signer},
    word,
};
use crate::{FIRMWARE_KEY_ALGORITHM, FN_DSA_512_PUBLIC_KEY_LEN, fn_dsa_512_raw_key};
use anyhow::{Context, Result, ensure};
use fn_dsa_vrfy::{DomainContext, HASH_ID_SHA256, VerifyingKey as _, VerifyingKey512};
use sha2::{Digest, Sha256};
use std::process::Command;

/// `IMAGE_TLV_KEYHASH`.
pub const KEYHASH: u16 = 0x01;
/// `IMAGE_TLV_PUBKEY`.
pub const PUBKEY: u16 = 0x02;
/// `IMAGE_TLV_SHA256`.
pub const SHA256: u16 = 0x10;
/// `IMAGE_TLV_SIG_PURE`.
pub const SIG_PURE: u16 = 0x25;
/// microtun boot's vendor-range `fn-dsa-512-prov` signature TLV. Must match
/// `microtun_boot_core::image::tlv::FN_DSA_512_EXP_SIG`.
pub const FN_DSA_512_EXP_SIG: u16 = 0xf206;
/// Fixed-size `fn-dsa-512-prov` signature length.
pub const FN_DSA_512_SIGNATURE_LEN: usize = 666;
/// microtun-signer's fixed firmware signing context.
pub const FN_DSA_CONTEXT: &[u8] = b"microtun-firmware-v1";

const TLV_INFO_MAGIC: u16 = 0x6907;
const TLV_PROT_INFO_MAGIC: u16 = 0x6908;

/// A firmware signing key's public half: microtun-signer's `fn-dsa-512-prov`
/// `SubjectPublicKeyInfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwarePublicKey {
    spki: Vec<u8>,
    raw: [u8; FN_DSA_512_PUBLIC_KEY_LEN],
}

impl FirmwarePublicKey {
    pub fn from_spki_der(der: &[u8]) -> Result<Self> {
        let raw = fn_dsa_512_raw_key(der).with_context(|| {
            format!(
                "not a microtun-signer {FIRMWARE_KEY_ALGORITHM} public key ({} bytes)",
                der.len()
            )
        })?;
        Ok(Self {
            spki: der.to_vec(),
            raw,
        })
    }

    /// From `microtun-signer public-key` output.
    pub fn from_pem(pem: &str) -> Result<Self> {
        let pem = pem::parse(pem).context("invalid public key PEM")?;
        ensure!(pem.tag() == "PUBLIC KEY", "expected a PUBLIC KEY PEM");
        Self::from_spki_der(pem.contents())
    }

    /// The DER `SubjectPublicKeyInfo` (the `PUBKEY` TLV value).
    pub fn spki_der(&self) -> &[u8] {
        &self.spki
    }

    /// SHA-256 of the DER `SubjectPublicKeyInfo` (the `KEYHASH` TLV value).
    pub fn key_hash(&self) -> [u8; 32] {
        Sha256::digest(&self.spki).into()
    }

    /// Check a signature over a SHA-256 `digest`, as microtun boot does.
    pub fn verify_digest(&self, digest: &[u8], signature: &[u8]) -> Result<()> {
        ensure!(digest.len() == 32, "FN-DSA firmware digests are SHA-256");
        ensure!(
            signature.len() == FN_DSA_512_SIGNATURE_LEN,
            "{FIRMWARE_KEY_ALGORITHM} signatures are {FN_DSA_512_SIGNATURE_LEN} bytes, got {}",
            signature.len()
        );
        let key = VerifyingKey512::decode(&self.raw).context("invalid FN-DSA public key")?;
        ensure!(
            key.verify(
                signature,
                &DomainContext(FN_DSA_CONTEXT),
                &HASH_ID_SHA256,
                digest
            ),
            "FN-DSA signature mismatch"
        );
        Ok(())
    }
}

/// MCUboot slot geometry. Board crates provide constructors
/// (`microtun_boot_tools_esp::geometry()`, etc.).
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub header: u32,
    pub slot: u32,
    pub erase: u32,
    pub write: u32,
    pub rom_fixed: Option<u32>,
    pub class: &'static str,
}
impl Geometry {
    pub fn max_image(&self) -> Result<usize> {
        ensure!(
            self.erase > 0 && self.write > 0 && self.slot.is_multiple_of(self.erase),
            "invalid slot geometry"
        );
        let trailer = u64::from(self.slot / self.erase) * 3 * u64::from(self.write) + 48;
        let available = u64::from(self.slot)
            .checked_sub(trailer)
            .context("slot too small for trailer")?;
        Ok((available / u64::from(self.erase) * u64::from(self.erase)) as usize)
    }
}

#[derive(Debug)]
pub struct SignedImage {
    pub load_address: u32,
    pub header_size: usize,
    pub body_size: usize,
    pub flags: u32,
    pub size: usize,
}
type Tlvs<'a> = Vec<(u16, &'a [u8])>;
fn tlvs(data: &[u8], offset: usize, magic: u16, limit: usize) -> Result<(usize, Tlvs<'_>)> {
    ensure!(
        offset + 4 <= limit && half(data, offset)? == magic,
        "invalid TLV info"
    );
    let len = usize::from(half(data, offset + 2)?);
    let end = offset.checked_add(len).context("TLV offset overflow")?;
    ensure!(
        len >= 4 && end <= limit,
        "TLVs overlap trailer or exceed image"
    );
    let mut cursor = offset + 4;
    let mut entries = Vec::new();
    while cursor < end {
        ensure!(cursor + 4 <= end, "truncated TLV header");
        let kind = half(data, cursor)?;
        let len = usize::from(half(data, cursor + 2)?);
        cursor += 4;
        ensure!(cursor + len <= end, "truncated TLV value");
        entries.push((kind, bytes(data, cursor, len)?));
        cursor += len;
    }
    Ok((end, entries))
}

/// End of the protected TLV area (the signed digest's extent), the unprotected
/// TLV area's entries and its end.
struct Layout<'a> {
    hashed: usize,
    entries: Tlvs<'a>,
    end: usize,
}

fn layout(data: &[u8], geometry: Geometry) -> Result<Layout<'_>> {
    ensure!(
        data.len() >= 32 && data.len() <= geometry.slot as usize && word(data, 0)? == 0x96f3b83d,
        "invalid signed image/header"
    );
    let header = usize::from(half(data, 8)?);
    let protected = usize::from(half(data, 10)?);
    let body = word(data, 12)? as usize;
    let limit = data.len().min(geometry.max_image()?);
    ensure!(
        header >= 32 && header.checked_add(body).is_some_and(|end| end <= limit),
        "image overlaps trailer sectors"
    );
    let mut offset = header + body;
    if protected != 0 {
        let (end, _) = tlvs(data, offset, TLV_PROT_INFO_MAGIC, limit)?;
        ensure!(end - offset == protected, "protected TLV size mismatch");
        offset = end;
    }
    let (end, entries) = tlvs(data, offset, TLV_INFO_MAGIC, limit)?;
    Ok(Layout {
        hashed: offset,
        entries,
        end,
    })
}

/// Check a signed image's structure, `SHA256` TLV and single
/// `fn-dsa-512-prov` signature, and with `public` also that the signature is
/// that key's and the image names it (`KEYHASH` or `PUBKEY`).
pub fn inspect(
    data: &[u8],
    geometry: Geometry,
    public: Option<&FirmwarePublicKey>,
) -> Result<SignedImage> {
    let Layout {
        hashed,
        entries,
        end,
    } = layout(data, geometry)?;
    let digest = Sha256::digest(&data[..hashed]);
    let (mut hash, mut signature, mut key) = (false, false, false);
    for (kind, value) in entries {
        match kind {
            SHA256 => {
                ensure!(!hash && value == &digest[..], "SHA256 mismatch/duplicate");
                hash = true;
            }
            KEYHASH if public.is_some() => {
                key |= value == public.unwrap().key_hash();
            }
            PUBKEY if public.is_some() => {
                key |= value == public.unwrap().spki_der();
            }
            FN_DSA_512_EXP_SIG => {
                ensure!(!signature, "duplicate FN-DSA signature");
                ensure!(
                    value.len() == FN_DSA_512_SIGNATURE_LEN,
                    "invalid FN-DSA signature length {}",
                    value.len()
                );
                if let Some(public) = public {
                    public.verify_digest(&digest, value)?;
                }
                signature = true;
            }
            SIG_PURE => anyhow::bail!("pure signatures are unsupported"),
            _ => {}
        }
    }
    ensure!(
        hash && signature && (public.is_none() || key),
        "missing SHA256, signature or trusted key"
    );
    Ok(SignedImage {
        load_address: word(data, 4)?,
        header_size: usize::from(half(data, 8)?),
        body_size: word(data, 12)? as usize,
        flags: word(data, 16)?,
        size: end,
    })
}

/// Add the `KEYHASH` and `FN_DSA_512_EXP_SIG` TLVs to an unsigned imgtool
/// image whose `SHA256` TLV matches `digest`. With `--pad`, the TLVs take
/// the place of erased padding in front of the trailer, so the slot image
/// keeps its size and trailer.
fn append_signature(
    unsigned: &[u8],
    geometry: Geometry,
    public: &FirmwarePublicKey,
    signature: &[u8],
) -> Result<Vec<u8>> {
    let Layout {
        hashed,
        entries,
        end,
    } = layout(unsigned, geometry)?;
    let digest = Sha256::digest(&unsigned[..hashed]);
    let mut hash = false;
    for (kind, value) in &entries {
        match *kind {
            SHA256 => {
                ensure!(
                    !hash && *value == &digest[..],
                    "imgtool SHA256 TLV mismatch/duplicate"
                );
                hash = true;
            }
            KEYHASH | PUBKEY | SIG_PURE | FN_DSA_512_EXP_SIG => {
                anyhow::bail!("imgtool output is already signed (TLV {kind:#x})")
            }
            _ => {}
        }
    }
    ensure!(hash, "imgtool did not add a SHA256 TLV");
    public.verify_digest(&digest, signature)?;

    let mut added = Vec::new();
    for (kind, value) in [
        (KEYHASH, &public.key_hash()[..]),
        (FN_DSA_512_EXP_SIG, signature),
    ] {
        added.extend_from_slice(&kind.to_le_bytes());
        added.extend_from_slice(&u16::try_from(value.len())?.to_le_bytes());
        added.extend_from_slice(value);
    }
    let total = u16::try_from(end - hashed + added.len()).context("TLV area too large")?;

    let mut out = Vec::with_capacity(unsigned.len().max(end + added.len()));
    out.extend_from_slice(&unsigned[..end]);
    out[hashed + 2..hashed + 4].copy_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&added);
    if unsigned.len() > end {
        // imgtool --pad: erased bytes up to the trailer.
        let padding = unsigned
            .get(end..end + added.len())
            .context("signature TLVs do not fit in front of the trailer")?;
        ensure!(
            padding.iter().all(|&b| b == 0xff),
            "signature TLVs do not fit in front of the trailer"
        );
        out.extend_from_slice(&unsigned[end + added.len()..]);
    }
    Ok(out)
}

pub struct SignOptions {
    /// Signs the image digest; the key must be `fn-dsa-512-prov`.
    pub signer: Signer,
    pub version: String,
    pub counter: String,
    pub vendor: String,
    pub class: String,
    pub extra: Vec<String>,
}
impl SignOptions {
    /// Image settings from `IMAGE_VERSION`, `SECURITY_COUNTER`, `VID` and
    /// `CID`, signed by `signer`.
    pub fn new(geometry: Geometry, signer: Signer) -> Self {
        Self {
            signer,
            version: super::env("IMAGE_VERSION", "0.0.0"),
            counter: super::env("SECURITY_COUNTER", "0"),
            vendor: super::env("VID", "microtun.dev"),
            class: super::env("CID", geometry.class),
            extra: Vec::new(),
        }
    }
    /// [`SignOptions::new`] with the signer from the `MICROTUN_SIGNER_*`
    /// variables (default: the local [`FIRMWARE_DEV_KEY`]).
    pub fn from_env(geometry: Geometry) -> Result<Self> {
        Ok(Self::new(geometry, Signer::from_env(FIRMWARE_DEV_KEY)?))
    }
}
pub fn sign(payload: &[u8], geometry: Geometry, options: &SignOptions) -> Result<Vec<u8>> {
    ensure!(
        geometry.header as usize + payload.len() < geometry.max_image()?,
        "payload exceeds usable slot"
    );
    let dir = tempfile::tempdir()?;
    let raw = dir.path().join("payload.bin");
    let unsigned = dir.path().join("unsigned.bin");
    std::fs::write(&raw, payload)?;
    ensure!(
        !options.extra.iter().any(|arg| [
            "--key",
            "-k",
            "--fix-sig",
            "--fix-sig-pubkey",
            "--vector-to-sign",
            "--sig-out",
            "--public-key-format",
            "--pure"
        ]
        .iter()
        .any(|name| arg == name || arg.starts_with(&format!("{name}=")))),
        "extra imgtool arguments cannot override signing parameters"
    );
    let public = FirmwarePublicKey::from_pem(&options.signer.public_key()?).with_context(|| {
        format!("firmware signing requires a {FIRMWARE_KEY_ALGORITHM} microtun-signer key")
    })?;

    let mut cmd = Command::new(super::env("IMGTOOL", "imgtool"));
    cmd.args(["sign", "--sha", "256", "--header-size"])
        .arg(format!("{:#x}", geometry.header))
        .args(["--pad-header", "--align"])
        .arg(geometry.write.to_string())
        .args(["--max-align", "8", "--max-sectors"])
        .arg((geometry.slot / geometry.erase).to_string())
        .arg("--slot-size")
        .arg(format!("{:#x}", geometry.slot))
        .arg("--version")
        .arg(&options.version);
    let overridden = |name: &str| {
        options
            .extra
            .iter()
            .any(|arg| arg == name || arg.starts_with(&format!("{name}=")))
    };
    for (name, value) in [
        ("--security-counter", &options.counter),
        ("--vid", &options.vendor),
        ("--cid", &options.class),
    ] {
        if !overridden(name) {
            cmd.arg(name).arg(value);
        }
    }
    if let Some(address) = geometry.rom_fixed
        && !overridden("--rom-fixed")
    {
        cmd.arg("--rom-fixed").arg(format!("{address:#x}"));
    }
    // No key: imgtool writes the image, its SHA256 TLV and any trailer.
    super::run(cmd.args(&options.extra).arg(&raw).arg(&unsigned))?;
    let unsigned = std::fs::read(&unsigned)?;

    let digest = Sha256::digest(&unsigned[..layout(&unsigned, geometry)?.hashed]);
    let signature = options.signer.sign_digest(&digest)?;
    public
        .verify_digest(&digest, &signature)
        .context("microtun-signer's signature does not match its public key")?;
    let data = append_signature(&unsigned, geometry, &public, &signature)?;
    inspect(&data, geometry, Some(&public))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn_dsa::{
        FN_DSA_LOGN_512, KeyPairGenerator as _, KeyPairGenerator512, SigningKey as _,
        SigningKey512, sign_key_size,
    };

    const GEOMETRY: Geometry = Geometry {
        header: 0x20,
        slot: 0x8000,
        erase: 0x1000,
        write: 4,
        rom_fixed: None,
        class: "test",
    };

    fn key_pair() -> (Vec<u8>, FirmwarePublicKey) {
        let mut secret = vec![0; sign_key_size(FN_DSA_LOGN_512)];
        let mut raw = [0; FN_DSA_512_PUBLIC_KEY_LEN];
        KeyPairGenerator512::default().keygen(
            FN_DSA_LOGN_512,
            &mut rand_core::OsRng,
            &mut secret,
            &mut raw,
        );
        let spki = [&crate::FN_DSA_512_SPKI_PREFIX[..], &raw[..]].concat();
        (secret, FirmwarePublicKey::from_spki_der(&spki).unwrap())
    }

    fn sign(secret: &[u8], context: &[u8], digest: &[u8]) -> Vec<u8> {
        let mut key = SigningKey512::decode(secret).unwrap();
        let mut signature = vec![0; FN_DSA_512_SIGNATURE_LEN];
        key.sign(
            &mut rand_core::OsRng,
            &DomainContext(context),
            &HASH_ID_SHA256,
            digest,
            &mut signature,
        )
        .unwrap();
        signature
    }

    /// What `imgtool sign` without a key writes: header, body and the
    /// SHA256 TLV, optionally padded to the slot with a trailer.
    fn unsigned_image(pad: bool) -> Vec<u8> {
        let mut image = vec![0; 0x20];
        image[..4].copy_from_slice(&0x96f3b83du32.to_le_bytes());
        image[8..10].copy_from_slice(&0x20u16.to_le_bytes());
        image[12..16].copy_from_slice(&100u32.to_le_bytes());
        image.extend((0..100).map(|i| i as u8));
        let digest = Sha256::digest(&image);
        image.extend_from_slice(&TLV_INFO_MAGIC.to_le_bytes());
        image.extend_from_slice(&40u16.to_le_bytes());
        image.extend_from_slice(&SHA256.to_le_bytes());
        image.extend_from_slice(&32u16.to_le_bytes());
        image.extend_from_slice(&digest);
        if pad {
            image.resize(GEOMETRY.slot as usize - 16, 0xff);
            image.extend_from_slice(&[0x77; 16]); // stand-in for the trailer
        }
        image
    }

    #[test]
    fn signature_tlvs_are_appended_and_checked() {
        let (secret, public) = key_pair();
        for pad in [false, true] {
            let unsigned = unsigned_image(pad);
            let digest = Sha256::digest(&unsigned[..0x20 + 100]);
            let signature = sign(&secret, FN_DSA_CONTEXT, &digest);
            let signed = append_signature(&unsigned, GEOMETRY, &public, &signature).unwrap();
            let info = inspect(&signed, GEOMETRY, Some(&public)).unwrap();
            assert_eq!(
                info.size,
                0x20 + 100 + 40 + 36 + 4 + FN_DSA_512_SIGNATURE_LEN
            );
            if pad {
                assert_eq!(signed.len(), unsigned.len());
                assert_eq!(&signed[signed.len() - 16..], &[0x77; 16]);
            } else {
                assert_eq!(signed.len(), info.size);
            }
            inspect(&signed, GEOMETRY, None).unwrap();
            let (_, other) = key_pair();
            assert!(inspect(&signed, GEOMETRY, Some(&other)).is_err());
            assert!(append_signature(&signed, GEOMETRY, &public, &signature).is_err());
        }
    }

    #[test]
    fn signer_output_must_be_a_firmware_signature_of_the_digest() {
        let (secret, public) = key_pair();
        let unsigned = unsigned_image(false);
        let digest = Sha256::digest(&unsigned[..0x20 + 100]);
        for bad in [
            sign(&secret, b"", &digest),
            sign(&secret, FN_DSA_CONTEXT, &[0; 32]),
            sign(&key_pair().0, FN_DSA_CONTEXT, &digest),
            sign(&secret, FN_DSA_CONTEXT, &digest)[..665].to_vec(),
        ] {
            assert!(append_signature(&unsigned, GEOMETRY, &public, &bad).is_err());
        }
    }

    #[test]
    fn only_fn_dsa_512_public_keys_are_accepted() {
        let (_, public) = key_pair();
        let pem = pem::encode(&pem::Pem::new("PUBLIC KEY", public.spki_der()));
        assert_eq!(FirmwarePublicKey::from_pem(&pem).unwrap(), public);
        let mut wrong_oid = public.spki_der().to_vec();
        wrong_oid[14] ^= 1;
        assert!(FirmwarePublicKey::from_spki_der(&wrong_oid).is_err());
        assert!(FirmwarePublicKey::from_spki_der(&public.spki_der()[..916]).is_err());
    }
}
