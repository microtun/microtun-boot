mod common;

use common::*;
use microtun_boot_core::{
    Error, ImageError, ImageVersion, Policy, PublicKey,
    image::{flags, tlv},
    security_config_fingerprint,
    trailer::{Flag, MagicState, Trailer},
    validate::validate_image,
};

fn slot_with(image: &[u8]) -> SimFlash {
    let f = SimFlash::new(SLOT_SIZE, &Power::default());
    f.program(0, image);
    f
}

fn max() -> u32 {
    Trailer::for_slot::<SimFlash>(SLOT_SIZE as u32)
        .unwrap()
        .max_image_size()
}

/// The microtun-signer key (`data/test-fn-dsa-512.pem`, a local-store key)
/// that signed the `data/signed*.bin` fixtures through the host tools.
fn fixture_key() -> PublicKey {
    PublicKey::from_spki_der(include_bytes!("data/test-fn-dsa-512.pub.der")).unwrap()
}

fn replace_signature(image: &mut Vec<u8>, replacement: &[u8], kind: u16) {
    let hdr = u16::from_le_bytes(image[8..10].try_into().unwrap()) as usize;
    let prot = u16::from_le_bytes(image[10..12].try_into().unwrap()) as usize;
    let payload = u32::from_le_bytes(image[12..16].try_into().unwrap()) as usize;
    let start = hdr + payload + prot;
    let mut off = start + 4;
    while off < image.len() {
        let tag = u16::from_le_bytes(image[off..off + 2].try_into().unwrap());
        let len = u16::from_le_bytes(image[off + 2..off + 4].try_into().unwrap()) as usize;
        if tag == tlv::FN_DSA_512_EXP_SIG {
            image.splice(off + 4..off + 4 + len, replacement.iter().copied());
            image[off..off + 2].copy_from_slice(&kind.to_le_bytes());
            image[off + 2..off + 4].copy_from_slice(&(replacement.len() as u16).to_le_bytes());
            let total = (image.len() - start) as u16;
            image[start + 2..start + 4].copy_from_slice(&total.to_le_bytes());
            return;
        }
        off += 4 + len;
    }
    panic!("missing signature");
}

#[test]
fn fn_dsa_public_key_encoding_and_validation() {
    use microtun_boot_core::validate::{FN_DSA_512_SPKI_LEN, FN_DSA_512_SPKI_PREFIX};
    use sha2::{Digest as _, Sha256};
    let der = include_bytes!("data/test-fn-dsa-512.pub.der");
    assert_eq!(der.len(), FN_DSA_512_SPKI_LEN);
    assert_eq!(der[..20], FN_DSA_512_SPKI_PREFIX);
    let key = fixture_key();
    assert_eq!(key.key_hash().as_slice(), &Sha256::digest(der)[..]);
    assert_eq!(key.as_bytes().as_slice(), &der[20..]);
    assert_eq!(key.as_bytes()[0], 0x09, "degree 512");
    assert_eq!(
        PublicKey::from_raw(key.as_bytes()).unwrap().key_hash(),
        key.key_hash()
    );
    for len in [0, 20, 916, 918] {
        let mut truncated = der.to_vec();
        truncated.resize(len, 0);
        assert!(PublicKey::from_spki_der(&truncated).is_err());
    }
    // Another algorithm OID.
    let mut wrong_oid = *der;
    wrong_oid[14] ^= 1;
    assert!(PublicKey::from_spki_der(&wrong_oid).is_err());
    // Wrong degree byte, and coefficients out of range.
    let mut wrong_degree = *key.as_bytes();
    wrong_degree[0] = 0x0a;
    assert!(PublicKey::from_raw(&wrong_degree).is_err());
    assert!(PublicKey::from_raw(&[0xff; 897]).is_err());
}

#[test]
fn security_config_fingerprint_tracks_effective_authentication_config() {
    let keys = [public_key(&other_signing_key()), public_key(&signing_key())];
    let base = Policy::default();
    let fingerprint = security_config_fingerprint(&keys, &base);

    let reversed = [keys[1].clone(), keys[0].clone()];
    assert_ne!(fingerprint, security_config_fingerprint(&reversed, &base));

    for changed in [
        Policy {
            min_version: Some(ImageVersion::new(1, 2, 3, 0)),
            ..base
        },
        Policy {
            min_security_counter: Some(7),
            ..base
        },
        Policy {
            vid: Some([1; 16]),
            ..base
        },
        Policy {
            cid: Some([2; 16]),
            ..base
        },
    ] {
        assert_ne!(fingerprint, security_config_fingerprint(&keys, &changed));
    }

    // The build component is intentionally not part of min-version semantics.
    let min_a = Policy {
        min_version: Some(ImageVersion::new(1, 2, 3, 4)),
        ..base
    };
    let min_b = Policy {
        min_version: Some(ImageVersion::new(1, 2, 3, 99)),
        ..base
    };
    assert_eq!(
        security_config_fingerprint(&keys, &min_a),
        security_config_fingerprint(&keys, &min_b)
    );

    // Lock the versioned security-config fingerprint encoding for the
    // bootloader-internal prepared-plan recheck (not the BootInfo ABI).
    // This key is the checked-in microtun-signer SPKI fixture.
    let vector_policy = Policy {
        min_version: Some(ImageVersion::new(1, 2, 3, 99)),
        min_security_counter: Some(7),
        vid: Some([1; 16]),
        cid: Some([2; 16]),
    };
    let vector = security_config_fingerprint(&[fixture_key()], &vector_policy);
    assert_eq!(
        *vector.as_bytes(),
        [
            0xD7, 0x44, 0x9A, 0xD3, 0x18, 0xC2, 0x5D, 0xE2, 0xE5, 0xB9, 0x28, 0x1E, 0x5E, 0x0B,
            0xE0, 0x4C, 0xA7, 0x3D, 0x1E, 0xE4, 0xFE, 0xC0, 0xA3, 0x36, 0x8C, 0x66, 0xFE, 0x69,
            0xC8, 0x56, 0x52, 0xAA
        ]
    );
}

#[test]
fn fn_dsa_requires_the_firmware_profile() {
    use fn_dsa::{HASH_ID_RAW, HASH_ID_SHA256, HASH_ID_SHA512};
    use microtun_boot_core::validate::FN_DSA_CONTEXT;
    use sha2::{Digest as _, Sha256};
    let base = build_image(&Spec::new((1, 0, 0, 0), 5000, 1));
    let keys = [public_key(&signing_key())];
    let digest: [u8; 32] = Sha256::digest(&base[..32 + 5000]).into();
    let check =
        |image: &[u8]| validate_image(&mut slot_with(image), &keys, &Policy::default(), max());
    let key = signing_key();
    let mut image = base.clone();
    replace_signature(
        &mut image,
        &key.sign_digest(&digest),
        tlv::FN_DSA_512_EXP_SIG,
    );
    check(&image).unwrap();

    // Only microtun-signer's exact signing profile verifies.
    for wrong in [
        key.sign_with(b"", &HASH_ID_SHA256, &digest),
        key.sign_with(b"microtun-firmware-v2", &HASH_ID_SHA256, &digest),
        key.sign_with(FN_DSA_CONTEXT, &HASH_ID_SHA512, &digest),
        key.sign_with(FN_DSA_CONTEXT, &HASH_ID_RAW, &digest),
        key.sign_with(FN_DSA_CONTEXT, &HASH_ID_RAW, &base[..32 + 5000]),
        other_signing_key().sign_digest(&digest),
    ] {
        let mut image = base.clone();
        replace_signature(&mut image, &wrong, tlv::FN_DSA_512_EXP_SIG);
        assert_eq!(
            check(&image),
            Err(Error::Image(ImageError::SignatureInvalid))
        );
    }
    // Only the fixed-size encoding is accepted.
    let good = key.sign_digest(&digest);
    for bad in [vec![], good[..665].to_vec(), [&good[..], &[0]].concat()] {
        let mut image = base.clone();
        replace_signature(&mut image, &bad, tlv::FN_DSA_512_EXP_SIG);
        assert_eq!(
            check(&image),
            Err(Error::Image(ImageError::InvalidTlvLength(
                tlv::FN_DSA_512_EXP_SIG
            )))
        );
    }
    let mut garbage = good.clone();
    garbage[0] = 0x3a; // header of a degree-1024 signature
    for bad in [vec![0; 666], vec![0xff; 666], garbage] {
        let mut image = base.clone();
        replace_signature(&mut image, &bad, tlv::FN_DSA_512_EXP_SIG);
        assert_eq!(
            check(&image),
            Err(Error::Image(ImageError::SignatureInvalid))
        );
    }
    // Other algorithms' signature TLVs cannot satisfy validation.
    for kind in [tlv::ECDSA_SIG, tlv::ED25519] {
        let mut image = image.clone();
        replace_signature(&mut image, &[0; 64], kind);
        assert_eq!(
            check(&image),
            Err(Error::Image(ImageError::MissingSignature))
        );
    }
}

#[test]
fn full_public_key_tlv_names_the_key() {
    let keys = [public_key(&other_signing_key()), public_key(&signing_key())];
    let mut spec = Spec::new((1, 0, 0, 0), 3000, 4);
    spec.pubkey_tlv = true;
    let v = validate_image(
        &mut slot_with(&build_image(&spec)),
        &keys,
        &Policy::default(),
        max(),
    )
    .unwrap();
    assert_eq!(v.key_index(), 1);
    spec.key = untrusted_signing_key();
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&spec)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::UnknownKey))
    );
}

#[test]
fn trailer_layout_matches_upstream() {
    let t = Trailer::for_slot::<SimFlash>(SLOT_SIZE as u32).unwrap();
    let s = SLOT_SIZE as u32;
    assert_eq!(t.magic_off(), s - 16);
    assert_eq!(t.image_ok_off(), s - 24);
    assert_eq!(t.copy_done_off(), s - 32);
    assert_eq!(t.swap_info_off(), s - 40);
    assert_eq!(t.swap_size_off(), s - 48);
    // 32 sectors * 3 states * 4 bytes + 48 bytes of fields.
    assert_eq!(t.total_size(), 32 * 3 * 4 + 48);
    assert_eq!(t.max_image_size(), s - SECTOR as u32);
}

/// imgtool's unsigned output plus the host tools' signature TLVs, signed by
/// microtun-signer.
#[test]
fn accepts_host_tool_image_with_policy() {
    let mut f = slot_with(include_bytes!("data/signed.bin"));
    let policy = Policy {
        min_version: Some(ImageVersion::new(1, 2, 0, 0)),
        min_security_counter: Some(7),
        ..Policy::default()
    }
    .with_imgtool_ids("example.com", "esp32c3-app")
    .unwrap();
    let keys = [public_key(&other_signing_key()), fixture_key()];
    let v = validate_image(&mut f, &keys, &policy, max()).unwrap();
    assert_eq!(v.key_index(), 1);
    assert_eq!(v.header().hdr_size, 0x1000);
    assert_eq!(v.header().version, ImageVersion::new(1, 2, 3, 4));
    assert_eq!(v.security_counter(), Some(7));
    assert_eq!(v.size() as usize, include_bytes!("data/signed.bin").len());

    let wrong = Policy::default()
        .with_imgtool_ids("example.com", "other")
        .unwrap();
    assert_eq!(
        validate_image(&mut f, &keys, &wrong, max()),
        Err(Error::Image(ImageError::WrongCid))
    );
    let too_new = Policy {
        min_version: Some(ImageVersion::new(1, 3, 0, 0)),
        ..Policy::default()
    };
    assert_eq!(
        validate_image(&mut f, &keys, &too_new, max()),
        Err(Error::Image(ImageError::VersionTooLow))
    );
    let counter = Policy {
        min_security_counter: Some(8),
        ..Policy::default()
    };
    assert_eq!(
        validate_image(&mut f, &keys, &counter, max()),
        Err(Error::Image(ImageError::SecurityCounterTooLow))
    );
    let only_other = [public_key(&other_signing_key())];
    assert_eq!(
        validate_image(&mut f, &only_other, &Policy::default(), max()),
        Err(Error::Image(ImageError::UnknownKey))
    );
}

#[test]
fn reads_imgtool_confirmed_trailer() {
    let mut f = slot_with(include_bytes!("data/signed-padded-confirmed.bin"));
    let t = Trailer::for_slot::<SimFlash>(SLOT_SIZE as u32).unwrap();
    let s = t.read_state(&mut f).unwrap();
    assert_eq!(s.magic, MagicState::Good);
    assert_eq!(s.image_ok, Flag::Set);
    assert_eq!(s.copy_done, Flag::Unset);
    validate_image(&mut f, &[fixture_key()], &Policy::default(), max()).unwrap();
}

#[test]
fn detects_tampering() {
    let keys = [public_key(&signing_key())];
    let spec = Spec::new((1, 0, 0, 0), 5000, 1);

    let mut img = build_image(&spec);
    validate_image(&mut slot_with(&img), &keys, &Policy::default(), max()).unwrap();

    img[0x20 + 100] ^= 1;
    assert_eq!(
        validate_image(&mut slot_with(&img), &keys, &Policy::default(), max()),
        Err(Error::Image(ImageError::HashMismatch))
    );

    let mut bad_sig = spec.clone();
    bad_sig.corrupt_signature = true;
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&bad_sig)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::SignatureInvalid))
    );

    let mut sneaky = spec.clone();
    sneaky.extra_unprotected = Some(tlv::SEC_CNT);
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&sneaky)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::UnprotectedTlvNotAllowed(
            tlv::SEC_CNT
        )))
    );

    // Upstream never allows the decompression TLVs outside the protected
    // area (imgtool puts them in the protected area).
    let mut unprot_decomp = spec.clone();
    unprot_decomp.extra_unprotected = Some(tlv::DECOMP_SIZE);
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&unprot_decomp)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::UnprotectedTlvNotAllowed(
            tlv::DECOMP_SIZE
        )))
    );

    // imgtool `--pure` puts SIG_PURE in the unprotected area.
    let mut pure = spec.clone();
    pure.extra_unprotected = Some(tlv::SIG_PURE);
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&pure)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::UnsupportedPureSignature))
    );

    let mut odd_hdr = spec.clone();
    odd_hdr.hdr_size = 0x200;
    odd_hdr.payload.truncate(4093); // unaligned TLV area
    validate_image(
        &mut slot_with(&build_image(&odd_hdr)),
        &keys,
        &Policy::default(),
        max(),
    )
    .unwrap();

    let big = Spec::new((1, 0, 0, 0), SLOT_SIZE - SECTOR, 1);
    assert_eq!(
        validate_image(
            &mut slot_with(&build_image(&big)),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::ImageTooLarge))
    );

    assert_eq!(
        validate_image(
            &mut SimFlash::new(SLOT_SIZE, &Power::default()),
            &keys,
            &Policy::default(),
            max()
        ),
        Err(Error::Image(ImageError::NoImage))
    );
}

#[test]
fn follows_upstream_tlv_semantics() {
    let keys = [public_key(&signing_key()), public_key(&other_signing_key())];
    let base = Spec::new((1, 0, 0, 0), 3000, 9);
    let check = |spec: &Spec| {
        validate_image(
            &mut slot_with(&build_image(spec)),
            &keys,
            &Policy::default(),
            max(),
        )
    };

    // A signature by an unknown key is skipped; a later one by a trusted
    // key is used (`bootutil_find_key` returns -1, the signature is ignored).
    let mut s = base.clone();
    s.key = untrusted_signing_key();
    assert_eq!(check(&s), Err(Error::Image(ImageError::UnknownKey)));
    s.extra_signers.push((other_signing_key(), false));
    assert_eq!(check(&s).unwrap().key_index(), 1);

    // The last checked signature decides, as upstream overwrites
    // `valid_signature` for every signature it verifies.
    let mut s = base.clone();
    s.extra_signers.push((other_signing_key(), true));
    assert_eq!(check(&s), Err(Error::Image(ImageError::SignatureInvalid)));
    let mut s = base.clone();
    s.corrupt_signature = true;
    s.extra_signers.push((other_signing_key(), false));
    assert_eq!(check(&s).unwrap().key_index(), 1);

    // A signature is paired with the key TLV in front of it.
    let mut s = base.clone();
    s.signature_before_key = true;
    assert_eq!(check(&s), Err(Error::Image(ImageError::MissingSignature)));

    // Single-image MCUboot ignores dependency TLVs.
    let mut s = base.clone();
    s.extra_protected
        .push((tlv::DEPENDENCY, vec![1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]));
    check(&s).unwrap();

    // Only encryption and compression flags make an image unusable;
    // RAM_LOAD (imgtool --load-addr) and unknown flags are ignored.
    let mut s = base.clone();
    s.flags = flags::RAM_LOAD | 0x8000_0000;
    s.load_addr = 0x3fc8_0000;
    check(&s).unwrap();
    for f in [flags::ENCRYPTED_AES128, flags::COMPRESSED_LZMA2] {
        let mut s = base.clone();
        s.flags = f;
        assert_eq!(
            check(&s),
            Err(Error::Image(ImageError::UnsupportedFlags(f)))
        );
    }

    // An erased header means "no image"; anything else that is not a valid
    // header is a corrupt image.
    let mut img = build_image(&base);
    img[0] = 0;
    assert_eq!(
        validate_image(&mut slot_with(&img), &keys, &Policy::default(), max()),
        Err(Error::Image(ImageError::InvalidHeader))
    );
}
