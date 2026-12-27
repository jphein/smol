//! #489: the HTTP/push OTA path's `<image-url>.manifest` verdict, host-tested.
//!
//! The firmware (`src/net/ota_http.rs`) used to carry its own parser, which no host test could
//! reach. These tests drive the pure verdict in `ota-proto` the way the watch does: a two-line
//! body (M, then 128 hex chars of ed25519 signature over M's exact bytes), verified BEFORE any
//! field of M is trusted. They sign with a THROWAWAY key (fixed seed) through the key-overridable
//! entry point; the real private key is never needed and never appears in the repo.

use ed25519_compact::{KeyPair, Seed};
use ota_proto::*;

fn kp(seed: u8) -> KeyPair {
    KeyPair::from_seed(Seed::from_slice(&[seed; 32]).unwrap())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const SHA: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// The body `ota_push.sh` writes: `printf '%s\n%s\n' "$M" "$SIG"`.
fn body_for(key: &KeyPair, m: &str) -> Vec<u8> {
    let sig = key.sk.sign(m.as_bytes(), None);
    format!("{m}\n{}\n", hex(sig.as_ref())).into_bytes()
}

fn good_m() -> String {
    format!("1766000000|123456|{SHA}")
}

const ME: &str = "c6-watch";

fn verdict(key: &KeyPair, body: &[u8]) -> Result<Announce, ManifestReject> {
    parse_signed_manifest_body_with(key.pk.as_ref().try_into().unwrap(), ME, body)
}

#[test]
fn valid_manifest_is_accepted_and_fields_are_the_signed_ones() {
    let k = kp(7);
    let a = verdict(&k, &body_for(&k, &good_m())).expect("a validly signed manifest");
    assert_eq!(a.build, 1_766_000_000);
    assert_eq!(a.size, 123_456);
    assert_eq!(hex(&a.sha256), SHA);
    assert_eq!(a.signed_msg(), good_m().as_bytes());
}

#[test]
fn crlf_and_missing_final_newline_are_tolerated_but_signature_still_binds_m() {
    let k = kp(7);
    let m = good_m();
    let sig = hex(k.sk.sign(m.as_bytes(), None).as_ref());
    assert!(verdict(&k, format!("{m}\r\n{sig}\r\n").as_bytes()).is_ok());
    assert!(verdict(&k, format!("{m}\n{sig}").as_bytes()).is_ok());
}

#[test]
fn a_signature_by_another_key_is_refused() {
    let signer = kp(9);
    let device = kp(7);
    assert_eq!(verdict(&device, &body_for(&signer, &good_m())).unwrap_err(), ManifestReject::BadSignature);
}

#[test]
fn tampering_with_any_signed_field_is_refused() {
    let k = kp(7);
    let sig = hex(k.sk.sign(good_m().as_bytes(), None).as_ref());
    for evil in [
        format!("1766000001|123456|{SHA}"),                                                        // build bumped
        format!("1766000000|123457|{SHA}"),                                                        // size changed
        format!("1766000000|123456|{}", SHA.replace("00", "01")),                                  // digest swapped
    ] {
        let body = format!("{evil}\n{sig}\n").into_bytes();
        assert_eq!(verdict(&k, &body).unwrap_err(), ManifestReject::BadSignature, "{evil}");
    }
}

#[test]
fn a_flipped_signature_bit_is_refused() {
    let k = kp(7);
    let mut sig = k.sk.sign(good_m().as_bytes(), None).to_vec();
    sig[10] ^= 1;
    let body = format!("{}\n{}\n", good_m(), hex(&sig)).into_bytes();
    assert_eq!(verdict(&k, &body).unwrap_err(), ManifestReject::BadSignature);
}

#[test]
fn a_signed_target_field_must_name_this_build() {
    // #610: the 4th field is the target id. A genuine, newer, correctly signed manifest for
    // another board must not pass, and neither may anything that is only nearly this build's id.
    let k = kp(7);
    for t in ["s3-cyd", "c5-cyd", "extra", "c6-watc", "c6-watchx", "C6-WATCH", " c6-watch"] {
        let m = format!("1766000000|123456|{SHA}|{t}");
        assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::WrongTarget, "{t:?}");
    }
}

#[test]
fn signed_but_malformed_fields_are_refused() {
    let k = kp(7);
    for m in [
        format!("abc|123456|{SHA}"),
        format!("1766000000|x|{SHA}"),
        format!("1766000000|123456|{}", &SHA[..62]),
        format!("1766000000|123456|{}zz", &SHA[..62]),
        "1766000000|123456".to_string(),
        "1766000000".to_string(),
        format!("99999999999|123456|{SHA}"), // build does not fit u32
        format!("-5|123456|{SHA}"),
    ] {
        assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::Malformed, "{m}");
    }
}

#[test]
fn oversize_m_is_refused_before_it_can_matter() {
    let k = kp(7);
    let m = format!("1766000000|123456|{SHA}{}", "0".repeat(SIGNED_MSG_MAX));
    let e = verdict(&k, &body_for(&k, &m)).unwrap_err();
    assert!(matches!(e, ManifestReject::Malformed | ManifestReject::BadSignature), "{e:?}");
}

#[test]
fn structural_garbage_is_refused_with_the_right_reason() {
    let k = kp(7);
    let sig = hex(k.sk.sign(good_m().as_bytes(), None).as_ref());
    assert_eq!(verdict(&k, b"").unwrap_err(), ManifestReject::Empty);
    assert_eq!(verdict(&k, b"\n").unwrap_err(), ManifestReject::Empty);
    assert_eq!(verdict(&k, &[0xff, 0xfe, b'\n', b'a']).unwrap_err(), ManifestReject::NotUtf8);
    assert_eq!(verdict(&k, format!("{}\n", good_m()).as_bytes()).unwrap_err(), ManifestReject::MissingSignature);
    assert_eq!(verdict(&k, format!("{}\n{}\n", good_m(), &sig[..126]).as_bytes()).unwrap_err(), ManifestReject::SignatureNotHex128);
    assert_eq!(verdict(&k, format!("{}\n{}00\n", good_m(), sig).as_bytes()).unwrap_err(), ManifestReject::SignatureNotHex128);
    let nothex = format!("{}zz", &sig[..126]);
    assert_eq!(verdict(&k, format!("{}\n{nothex}\n", good_m()).as_bytes()).unwrap_err(), ManifestReject::SignatureNotHex);
}

#[test]
fn trailing_lines_after_the_signature_are_refused() {
    let k = kp(7);
    let mut b = body_for(&k, &good_m());
    b.extend_from_slice(b"junk\n");
    assert_eq!(verdict(&k, &b).unwrap_err(), ManifestReject::Malformed);
}

#[test]
fn every_refusal_keeps_the_refused_prefix_net_task_classifies_on() {
    for r in [
        ManifestReject::NotUtf8,
        ManifestReject::Empty,
        ManifestReject::MissingSignature,
        ManifestReject::SignatureNotHex128,
        ManifestReject::SignatureNotHex,
        ManifestReject::BadSignature,
        ManifestReject::Malformed,
        ManifestReject::WrongTarget,
    ] {
        assert!(r.refusal().starts_with("refused:"), "{r:?}");
    }
    for r in [Reject::NotNewer, Reject::BelowFloor, Reject::BadSize] {
        assert!(r.refusal().starts_with("refused:"), "{r:?}");
    }
}

#[test]
fn the_real_fleet_key_refuses_a_throwaway_signature() {
    // The production entry point is wired to OTA_SIGNING_PUBKEY, not to whatever signed it.
    let k = kp(7);
    assert_eq!(parse_signed_manifest_body(ME, &body_for(&k, &good_m())).unwrap_err(), ManifestReject::BadSignature);
}

#[test]
fn http_gate_enforces_newer_build_and_slot_size() {
    let k = kp(7);
    let a = verdict(&k, &body_for(&k, &good_m())).unwrap();
    // newer than running, fits the slot
    assert_eq!(http_gate(&a, 1_765_999_999, 200_000), Ok(()));
    // equal or older than running (a stale-but-genuine manifest replay)
    assert_eq!(http_gate(&a, 1_766_000_000, 200_000), Err(Reject::NotNewer));
    assert_eq!(http_gate(&a, 1_800_000_000, 200_000), Err(Reject::NotNewer));
    // a running build too large for u32 must fail closed, not wrap to "older"
    assert_eq!(http_gate(&a, u64::MAX, 200_000), Err(Reject::NotNewer));
    // size larger than the slot
    assert_eq!(http_gate(&a, 0, 123_455), Err(Reject::BadSize));
    // size zero
    let z = verdict(&k, &body_for(&k, &format!("1766000000|0|{SHA}"))).unwrap();
    assert_eq!(http_gate(&z, 0, 200_000), Err(Reject::BadSize));
}

#[test]
fn a_valid_signature_does_not_excuse_a_wrong_image_digest() {
    let k = kp(7);
    let image = b"pretend firmware image";
    let m = format!("1766000000|{}|{}", image.len(), hex(&sha256(image)));
    let a = verdict(&k, &body_for(&k, &m)).unwrap();
    assert!(digest_matches(&a, &sha256(image)));
    assert!(!digest_matches(&a, &sha256(b"pretend firmware imagE")));
    assert!(!digest_matches(&a, &[0u8; 32]));
}

// ---- Oracle round 1 (sibling lane, 2026-12-26): mutants that survived, now killed ----------------

#[test]
fn a_signed_size_that_does_not_fit_u32_is_refused_not_truncated() {
    // 2^32 + 123456 would read as 123456 under an `as u32` cast.
    let k = kp(7);
    let m = format!("1766000000|4295090752|{SHA}");
    assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::Malformed);
}

#[test]
fn http_gate_narrows_wide_values_without_wrapping() {
    let k = kp(7);
    let a = verdict(&k, &body_for(&k, &good_m())).unwrap();
    // A running build of exactly 2^32 would be 0 under `as u32`, making any manifest "newer".
    assert_eq!(http_gate(&a, 1u64 << 32, 200_000), Err(Reject::NotNewer));
    assert_eq!(http_gate(&a, (1u64 << 32) + 5, 200_000), Err(Reject::NotNewer));
    // A slot of exactly 2^32 would be 0 under `as u32`, refusing everything; it must clamp, not wrap.
    assert_eq!(http_gate(&a, 0, 1u64 << 32), Ok(()));
    assert_eq!(http_gate(&a, 0, (1u64 << 32) + 1), Ok(()));
}

#[test]
fn the_digest_comparison_covers_every_byte() {
    let k = kp(7);
    let a = verdict(&k, &body_for(&k, &good_m())).unwrap();
    for i in 0..32 {
        let mut d = a.sha256;
        d[i] ^= 1;
        assert!(!digest_matches(&a, &d), "byte {i} ignored");
    }
    assert!(digest_matches(&a, &a.sha256));
}

#[test]
fn the_signature_is_checked_before_anything_else_in_the_body() {
    // A bad signature over a malformed M, or with trailing lines, must report BadSignature: that
    // pins verify-before-parse. A parser that looked at the fields (or the trailing lines) first
    // would report Malformed.
    let signer = kp(9);
    let device = kp(7);
    for m in [format!("1766000000|123456|{SHA}|extra"), format!("abc|1|{SHA}"), "x".to_string()] {
        assert_eq!(verdict(&device, &body_for(&signer, &m)).unwrap_err(), ManifestReject::BadSignature, "{m}");
    }
    let mut b = body_for(&signer, &good_m());
    b.extend_from_slice(b"trailing junk\n");
    assert_eq!(verdict(&device, &b).unwrap_err(), ManifestReject::BadSignature);
}

// ---- #610: the signed target id (phase 1: accepted when present, not yet required) ---------------

#[test]
fn a_manifest_naming_this_target_is_accepted_and_the_target_is_signed() {
    let k = kp(7);
    let m = format!("1766000000|123456|{SHA}|{ME}");
    let a = verdict(&k, &body_for(&k, &m)).expect("a manifest for this target");
    assert_eq!((a.build, a.size), (1_766_000_000, 123_456));
    assert_eq!(hex(&a.sha256), SHA);
    // The kept message is the WHOLE signed M: dropping the target would break re-verification.
    assert_eq!(a.signed_msg(), m.as_bytes());
    assert!(verify_signature_with(k.pk.as_ref().try_into().unwrap(), a.signed_msg(), a.sig()));
    // Rewriting the target of a genuine manifest breaks its signature.
    let sig = hex(k.sk.sign(format!("1766000000|123456|{SHA}|s3-cyd").as_bytes(), None).as_ref());
    assert_eq!(verdict(&k, format!("{m}\n{sig}\n").as_bytes()).unwrap_err(), ManifestReject::BadSignature);
}

#[test]
fn an_untargeted_manifest_is_still_accepted_in_phase_1() {
    // The publisher emits 3 fields until every fielded watch understands 4. Phase 3 flips this test.
    let k = kp(7);
    assert!(verdict(&k, &body_for(&k, &good_m())).is_ok());
}

#[test]
fn an_empty_target_or_a_fifth_field_is_malformed() {
    let k = kp(7);
    for tail in ["|", "||", "|c6-watch|", "|c6-watch|x"] {
        let m = format!("1766000000|123456|{SHA}{tail}");
        assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::Malformed, "{tail:?}");
    }
}

#[test]
fn a_target_does_not_excuse_bad_fields_and_the_widest_real_manifest_fits() {
    let k = kp(7);
    for m in [format!("abc|123456|{SHA}|{ME}"), format!("1766000000|123456|{}|{ME}", &SHA[..62])] {
        assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::Malformed, "{m}");
    }
    let widest = format!("{0}|{0}|{SHA}|{ME}", u32::MAX);
    assert!(widest.len() <= SIGNED_MSG_MAX);
    assert!(verdict(&k, &body_for(&k, &widest)).is_ok());
}

#[test]
fn the_mesh_form_still_refuses_a_fourth_field() {
    // `Announce::from_signed` is shared with the mesh path, whose frame already names a board.
    let m = format!("1766000000|123456|{SHA}|{ME}");
    assert!(Announce::from_signed(m.as_bytes(), &[0; 64]).is_none());
}

#[test]
fn a_signed_m_over_the_cap_with_valid_fields_is_malformed_not_a_panic() {
    // `from_fields` holds the HTTP path's only length cap. Every field here is valid and the
    // signature holds, so nothing but that cap stands between M and the 96-byte copy.
    let k = kp(7);
    let one_over = format!("{0}|{0}|{SHA}|{1}", u32::MAX, "abcdefghij");
    assert_eq!(one_over.len(), SIGNED_MSG_MAX + 1);
    // The clock family's manifest (`build|size|sha256hex|targethex`), signed by the same fleet key.
    let clock = format!("1766000000|123456|{SHA}|{}", &SHA[..32]);
    assert!(clock.len() > SIGNED_MSG_MAX);
    for m in [one_over, clock] {
        assert_eq!(verdict(&k, &body_for(&k, &m)).unwrap_err(), ManifestReject::Malformed, "{m}");
    }
}

#[test]
fn an_m_of_exactly_the_cap_is_accepted() {
    // The widest numbers with a 9-character id, the longest `OTA_TARGET` allows.
    let k = kp(7);
    let id = "abcdefghi";
    let m = format!("{0}|{0}|{SHA}|{id}", u32::MAX);
    assert_eq!(m.len(), SIGNED_MSG_MAX);
    let pk = k.pk.as_ref().try_into().unwrap();
    let a = parse_signed_manifest_body_with(pk, id, &body_for(&k, &m)).expect("M at the cap");
    assert_eq!(a.signed_msg(), m.as_bytes());
}
