//! Process-level tests for the offline `kanade app` manifest operations: real
//! files, real exit codes. No backend or NATS is reachable (the URLs point at
//! a closed port), proving the commands are local.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use sha2::{Digest, Sha256};

const IDENTITY: &str = r#"{"role":"cli","version":"1.2.3","os":"linux","arch":"aarch64","distro_abi":"musl","format":"tar_gz"}"#;
const OTHER_IDENTITY: &str = r#"{"role":"cli","version":"1.2.4","os":"linux","arch":"aarch64","distro_abi":"musl","format":"tar_gz"}"#;
const BANNER: &str = "VERIFIED (manifest describes this artifact and identity)";

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kanade"))
        .env("KANADE_NO_AUTOUPDATE", "1")
        .env_remove("KANADE_AUTH_TOKEN")
        .args([
            "--server",
            "nats://127.0.0.1:1",
            "--backend-url",
            "http://127.0.0.1:1",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("identity.json"), IDENTITY).unwrap();
        std::fs::write(dir.path().join("other.json"), OTHER_IDENTITY).unwrap();
        std::fs::write(dir.path().join("pkg.tar.gz"), b"artifact bytes").unwrap();
        Self { dir }
    }
    fn p(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }
    fn create(&self, out: &str) -> Output {
        run(&[
            "app",
            "create-manifest",
            "--identity",
            &self.p("identity.json"),
            "--package-id",
            "com.kanade.cli",
            "--min-os-version",
            "1.0",
            "--capability",
            "b_cap",
            "--capability",
            "a_cap",
            "--out",
            &self.p(out),
            &self.p("pkg.tar.gz"),
        ])
    }
    fn verify(&self, identity: &str, manifest: &str, artifact: &str) -> Output {
        run(&[
            "app",
            "verify-artifact",
            "--identity",
            &self.p(identity),
            &self.p(manifest),
            &self.p(artifact),
        ])
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn assert_rejected(o: &Output, needle: &str, what: &str) {
    assert_eq!(o.status.code(), Some(1), "{what}: {}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains(needle),
        "{what}: {}",
        text(&o.stderr)
    );
    assert!(!text(&o.stdout).contains(BANNER), "{what}");
}

#[test]
fn create_writes_the_canonical_v2_manifest_and_verify_accepts_it() {
    let f = Fixture::new();
    let c = f.create("m.json");
    assert!(c.status.success(), "{}", text(&c.stderr));
    let manifest = std::fs::read(f.p("m.json")).unwrap();
    let expected = format!(
        "{{\"manifest_version\":\"2.0\",\"identity\":{IDENTITY},\"package_id\":\"com.kanade.cli\",\
         \"min_os_version\":\"1.0\",\"required_agent_capabilities\":[\"a_cap\",\"b_cap\"],\
         \"sha256\":\"{}\",\"size_bytes\":14}}\n",
        hex_sha256(b"artifact bytes")
    );
    assert_eq!(text(&manifest), expected);
    let digest = format!("manifest sha256: {}", hex_sha256(&manifest));
    assert!(text(&c.stdout).contains(&digest), "{}", text(&c.stdout));

    let v = f.verify("identity.json", "m.json", "pkg.tar.gz");
    assert!(v.status.success(), "{}", text(&v.stderr));
    assert!(text(&v.stdout).contains(BANNER));
    assert!(text(&v.stdout).contains(&digest));

    // The trailing newline is optional on input.
    std::fs::write(f.p("bare.json"), &manifest[..manifest.len() - 1]).unwrap();
    assert!(
        f.verify("identity.json", "bare.json", "pkg.tar.gz")
            .status
            .success()
    );
}

#[test]
fn create_refuses_to_overwrite_and_requires_min_os_version() {
    let f = Fixture::new();
    assert!(f.create("m.json").status.success());
    let before = std::fs::read(f.p("m.json")).unwrap();
    std::fs::write(f.p("pkg.tar.gz"), b"other bytes").unwrap();
    let again = f.create("m.json");
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(std::fs::read(f.p("m.json")).unwrap(), before);

    let o = run(&[
        "app",
        "create-manifest",
        "--identity",
        &f.p("identity.json"),
        "--package-id",
        "x",
        "--out",
        &f.p("n.json"),
        &f.p("pkg.tar.gz"),
    ]);
    assert_eq!(o.status.code(), Some(2));
    assert!(!Path::new(&f.p("n.json")).exists());
}

#[test]
fn wrong_identity_artifact_digest_or_size_is_rejected() {
    let f = Fixture::new();
    assert!(f.create("m.json").status.success());
    std::fs::write(f.p("bad.bin"), b"artifact bytez").unwrap();
    std::fs::write(f.p("short.bin"), b"artifact").unwrap();
    for (id, art, needle) in [
        ("other.json", "pkg.tar.gz", "identity differs"),
        ("identity.json", "bad.bin", "artifact SHA-256 differs"),
        ("identity.json", "short.bin", "artifact size differs"),
    ] {
        let o = f.verify(id, "m.json", art);
        assert_rejected(&o, needle, &format!("{id} {art}"));
    }
}

#[test]
fn streamed_artifact_tampering_and_empty_files_are_rejected() {
    let f = Fixture::new();
    let mut bytes = vec![0x5a; 2 * 128 * 1024 + 17];
    std::fs::write(f.p("pkg.tar.gz"), &bytes).unwrap();
    let created = f.create("m.json");
    assert!(created.status.success(), "{}", text(&created.stderr));
    let verify = || f.verify("identity.json", "m.json", "pkg.tar.gz");
    assert!(verify().status.success());
    for offset in [0, 128 * 1024, bytes.len() - 1] {
        bytes[offset] ^= 1;
        std::fs::write(f.p("pkg.tar.gz"), &bytes).unwrap();
        assert_rejected(
            &verify(),
            "artifact SHA-256 differs",
            &format!("offset {offset}"),
        );
        bytes[offset] ^= 1;
    }
    bytes.push(0);
    std::fs::write(f.p("pkg.tar.gz"), &bytes).unwrap();
    assert_rejected(&verify(), "artifact size differs", "one byte longer");
    bytes.truncate(bytes.len() - 2);
    std::fs::write(f.p("pkg.tar.gz"), &bytes).unwrap();
    assert_rejected(&verify(), "artifact size differs", "one byte shorter");
    std::fs::write(f.p("pkg.tar.gz"), []).unwrap();
    assert_rejected(&verify(), "artifact file is empty", "empty artifact");
    let o = f.create("empty.json");
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("artifact file is empty"));
    assert!(!Path::new(&f.p("empty.json")).exists());
}

#[test]
fn non_canonical_malformed_and_tampered_manifests_are_rejected() {
    let f = Fixture::new();
    assert!(f.create("m.json").status.success());
    let good = std::fs::read_to_string(f.p("m.json")).unwrap();
    let compact = good.trim_end_matches('\n');
    let pretty =
        serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(compact).unwrap())
            .unwrap();
    let cases: Vec<(&str, String, &str)> = vec![
        ("spaced", compact.replacen("\":", "\": ", 1), "canonical"),
        ("pretty", pretty, "canonical"),
        ("crlf", format!("{compact}\r\n"), ""),
        ("two_newlines", format!("{compact}\n\n"), ""),
        (
            "reordered",
            compact.replacen(
                "\"package_id\":\"com.kanade.cli\",\"min_os_version\":\"1.0\"",
                "\"min_os_version\":\"1.0\",\"package_id\":\"com.kanade.cli\"",
                1,
            ),
            "",
        ),
        (
            "escaped",
            compact.replacen("com.kanade.cli", "com.kanade.\\u0063li", 1),
            "",
        ),
        ("truncated", compact[..compact.len() / 2].to_owned(), ""),
        ("null", compact.replacen("\"1.0\"", "null", 1), ""),
        (
            "missing",
            compact.replacen("\"min_os_version\":\"1.0\",", "", 1),
            "",
        ),
        (
            "unknown_field",
            compact.replacen(",\"size_bytes\":14}", ",\"size_bytes\":14,\"extra\":1}", 1),
            "",
        ),
        (
            "old_version",
            compact.replacen("\"2.0\"", "\"1.0\"", 1),
            "unsupported manifest_version",
        ),
        (
            "tampered_identity",
            compact.replacen("1.2.3", "1.2.4", 1),
            "identity differs",
        ),
    ];
    for (name, body, needle) in cases {
        let file = format!("{name}.json");
        std::fs::write(f.p(&file), body).unwrap();
        let o = f.verify("identity.json", &file, "pkg.tar.gz");
        assert_rejected(&o, needle, name);
    }
}

#[test]
fn clap_argument_errors_exit_two() {
    let o = run(&["app", "verify-artifact"]);
    assert_eq!(o.status.code(), Some(2));
    let o = run(&["app", "verify-artifact", "--trusted-key", "k.json"]);
    assert_eq!(o.status.code(), Some(2));
    let o = run(&["app", "create-manifest", "--min-os-version", "1"]);
    assert_eq!(o.status.code(), Some(2));
}
