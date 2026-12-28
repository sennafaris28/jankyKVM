//! Fixtures (`tests/fixtures`) are signed with a throwaway key whose private
//! half was never written to disk. The "release" holds two shell scripts.

use super::*;

const TARGET: &str = "x86_64-unknown-linux-gnu";
const NAME: &str = "jankykvm-v9.9.9-x86_64-unknown-linux-gnu.tar.gz";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn source() -> Source {
    let f = fixtures();
    Source {
        releases: format!("file://{}/releases.json", f.display()),
        downloads: format!("file://{}", f.display()),
        proto: "=file",
        key: std::fs::read_to_string(f.join("test-key.pub")).unwrap(),
        target: TARGET,
    }
}

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("jk-update-{tag}-{}", std::process::id()));
        fresh_dir(&d).unwrap();
        Tmp(d)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn v(s: &str) -> Version {
    s.parse().unwrap()
}

#[test]
fn versions_are_strict_and_ordered() {
    assert!(v("0.1.10") > v("0.1.9") && v("1.0.0") > v("0.99.99"));
    for bad in [
        "",
        "1",
        "1.2",
        "1.2.3.4",
        "1.2.3-rc1",
        "v1.2.3",
        "1.2.x",
        "01.2.3",
        "+1.2.3",
        "1..3",
        "1.2.3/../..",
        "99999999999.0.0",
    ] {
        assert!(bad.parse::<Version>().is_err(), "{bad:?}");
    }
    assert_eq!(parse_version_output("jankykvm 0.1.4\r\n"), Some(v("0.1.4")));
    assert_eq!(parse_version_output("other 0.1.4"), None);
    assert_eq!(current().to_string(), env!("CARGO_PKG_VERSION"));
}

fn release(tag: &str, assets: &[&str], draft: bool) -> serde_json::Value {
    let assets: Vec<_> = assets
        .iter()
        .map(|n| serde_json::json!({ "name": n }))
        .collect();
    serde_json::json!({"tag_name": tag, "draft": draft, "prerelease": true, "assets": assets})
}

#[test]
fn picks_newest_signed_release_for_this_platform() {
    let a = |ver: &str| format!("jankykvm-v{ver}-{TARGET}.tar.gz");
    let s = |ver: &str| format!("{}.minisig", a(ver));
    let list = serde_json::json!([
        release("v0.4.0", &["jankykvm-v0.4.0-other.zip"], false),
        release("v0.3.0", &[&a("0.3.0")], false),
        release("v0.2.0", &[&a("0.2.0"), &s("0.2.0")], false),
        release("v0.1.10", &[&a("0.1.10"), &s("0.1.10")], false),
        release("v9.0.0", &[&a("9.0.0"), &s("9.0.0")], true),
        release("nightly", &[], false),
    ]);
    let p = |cur: &str| pick(&list, &source(), v(cur)).unwrap();
    assert_eq!(p("0.1.9"), Check::Available(v("0.2.0")));
    assert_eq!(p("0.2.0"), Check::Unsigned(v("0.3.0")));
    assert_eq!(p("0.3.0"), Check::UpToDate, "never offers an older one");
    let err = serde_json::json!({"message": "API rate limit exceeded"});
    assert!(pick(&err, &source(), v("0.1.0")).is_err());
}

#[test]
fn signature_must_match_key_content_and_name() {
    let src = source();
    let key = src.key().unwrap();
    let file = fixtures().join("v9.9.9").join(NAME);
    let sig =
        std::fs::read_to_string(fixtures().join("v9.9.9").join(format!("{NAME}.minisig"))).unwrap();
    verify(&key, &sig, &file, NAME).unwrap();

    // Same valid file and signature offered as another version: refused.
    let e = verify(&key, &sig, &file, &NAME.replace("9.9.9", "9.9.10")).unwrap_err();
    assert!(e.contains("the signature is for"), "{e}");

    // The name inside the signature can't be edited.
    let forged = sig.replace("file:jankykvm-v9.9.9", "file:jankykvm-v9.9.10");
    assert_ne!(forged, sig);
    assert!(verify(&key, &forged, &file, &NAME.replace("9.9.9", "9.9.10")).is_err());

    // One changed byte.
    let t = Tmp::new("tamper");
    let bad = t.0.join(NAME);
    let mut b = std::fs::read(&file).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 1;
    std::fs::write(&bad, b).unwrap();
    assert!(verify(&key, &sig, &bad, NAME).is_err());

    // Another key (minisign-verify's documented example key).
    let other =
        PublicKey::from_base64("RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3").unwrap();
    assert!(verify(&other, &sig, &file, NAME).is_err());
    assert!(verify(&key, "junk", &file, NAME).is_err());
}

#[test]
fn a_missing_key_disables_updates() {
    let mut src = source();
    src.key = "untrusted comment: PLACEHOLDER\n".into();
    assert!(src.key().unwrap_err().contains("no release signing key"));
}

/// The whole path (list, download, verify, unpack, start) with real
/// curl and tar, over file://.
#[cfg(target_os = "linux")]
#[test]
fn stages_a_signed_release_and_refuses_a_tampered_one() {
    let t = Tmp::new("stage");
    let src = source();
    assert_eq!(
        check_with(&src, &t.0, v("0.1.8")).unwrap(),
        Check::Available(v("9.9.9"))
    );
    let cli = stage(&src, &t.0, v("9.9.9")).unwrap();
    assert!(cli.ends_with("jankykvm-v9.9.9-x86_64-unknown-linux-gnu/jankykvm"));

    // A "GitHub" that serves a modified archive with the original signature.
    let evil = Tmp::new("evil");
    let d = evil.0.join("v9.9.9");
    std::fs::create_dir(&d).unwrap();
    let from = fixtures().join("v9.9.9");
    let mut b = std::fs::read(from.join(NAME)).unwrap();
    b.push(0);
    std::fs::write(d.join(NAME), b).unwrap();
    let sig = format!("{NAME}.minisig");
    std::fs::copy(from.join(&sig), d.join(&sig)).unwrap();
    let mut src = source();
    src.downloads = format!("file://{}", evil.0.display());
    let t = Tmp::new("stage-evil");
    let e = stage(&src, &t.0, v("9.9.9")).unwrap_err();
    assert!(e.starts_with("REFUSED"), "{e}");
    assert!(
        !t.0.join("jankykvm-v9.9.9-x86_64-unknown-linux-gnu")
            .exists(),
        "must not unpack before verifying"
    );
    // The shipped source only speaks https.
    assert_eq!(Source::github().unwrap().proto, "=https");
}

/// System32's tar.exe must be able to read the .zip we ship.
#[test]
fn system_tar_unpacks_the_archive_type_we_ship() {
    let t = Tmp::new("unpack");
    let f = if cfg!(windows) {
        fixtures().join("sample.zip")
    } else {
        fixtures().join("v9.9.9").join(NAME)
    };
    unpack(&f, &t.0).unwrap();
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 1);
}

#[test]
fn system_curl_is_found_and_runs() {
    let out = command(&tool("curl").unwrap())
        .arg("--version")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("curl "));
}

#[test]
fn accepts_minisign_2_signatures() {
    let read = |n: &str| std::fs::read_to_string(fixtures().join(n)).unwrap();
    let key = PublicKey::decode(&read("test-key-slh.pub")).unwrap();
    let sig = read("slh.minisig");
    assert!((sig.len() as u64) < MAX_SIG);
    let file = fixtures().join("v9.9.9").join(NAME);
    verify(&key, &sig, &file, NAME).unwrap();
    assert!(verify(&key, &sig, &fixtures().join("test-key.pub"), NAME).is_err());
    // The two kinds of key don't accept each other's signatures.
    let old = PublicKey::decode(&read("test-key.pub")).unwrap();
    assert!(verify(&old, &sig, &file, NAME).is_err());
    let old_sig = read(&format!("v9.9.9/{NAME}.minisig"));
    assert!(verify(&key, &old_sig, &file, NAME).is_err());
}

/// A release can't go out with a key the updater can't read.
#[test]
fn compiled_in_key_is_usable() {
    PublicKey::decode(RELEASE_KEY).unwrap();
}
