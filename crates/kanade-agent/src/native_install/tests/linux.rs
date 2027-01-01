use super::*;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};

const TARGETS: [CliTarget; 2] = [CliTarget::LinuxX64, CliTarget::LinuxArm64];
const CODE: u64 = 176;
const ADDR: u64 = 0x400000;
const BIN_TMP: &str = "kanade.new";
const RCPT_TMP: &str = "cli.receipt.json.tmp";

fn stage_paths(fx: &Fx) -> [PathBuf; 2] {
    [
        fx.roots.install_dir.join(STAGING_DIR).join(BIN_TMP),
        fx.roots.deploy_dir.join(RCPT_TMP),
    ]
}

fn journal_bytes(fx: &Fx) -> Vec<u8> {
    std::fs::read(fx.roots.deploy_dir.join(JOURNAL_NAME)).unwrap()
}

fn assert_clean(fx: &Fx) {
    for path in stage_paths(fx) {
        assert!(
            matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "{path:?}"
        );
    }
}

fn operator_lock(fx: &Fx) -> FileLock {
    let dir = Dir::open_absolute(&fx.roots.deploy_dir, None, fx.roots.owner).unwrap();
    FileLock::acquire(&dir, LOCK_NAME, fx.roots.owner, Duration::ZERO)
        .unwrap()
        .unwrap()
}

fn faulted(
    fx: &Fx,
    target: CliTarget,
    f: impl Fn(Point) -> Fault + Send + Sync + 'static,
) -> Installer {
    inst(fx, target).with_faults(Box::new(Hook(Box::new(f))))
}

#[derive(Clone, Copy, Debug)]
enum Terminal {
    Fresh,
    Update,
    RolledBack,
    AbandonedStaged,
    AbandonedPrepared,
}

impl Terminal {
    const ALL: [Self; 5] = [
        Self::Fresh,
        Self::Update,
        Self::RolledBack,
        Self::AbandonedStaged,
        Self::AbandonedPrepared,
    ];

    fn crash(self, fx: &Fx, a: &Pkg, b: &Pkg) {
        let target = TARGETS[0];
        if !matches!(self, Self::Fresh) {
            run(fx, &inst(fx, target), a).unwrap();
        }
        let (fail, phase) = match self {
            Self::Fresh | Self::Update => (None, Phase::Committed),
            Self::RolledBack => (Some(Point::AfterReceiptSwap), Phase::RolledBack),
            Self::AbandonedStaged => (Some(Point::BeforePhase(Phase::BackedUp)), Phase::Abandoned),
            Self::AbandonedPrepared => (Some(Point::PartialStageWrite(RCPT_TMP)), Phase::Abandoned),
        };
        let installer = faulted(fx, target, move |p| {
            if Some(p) == fail {
                Fault::Errno(ENOSPC)
            } else if p == Point::AfterPhase(phase) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        });
        assert_eq!(
            run(fx, &installer, b),
            Err(InstallError::Interrupted),
            "{self:?}"
        );
        let j = fx.journal().unwrap();
        assert_eq!(j.phase, phase);
        assert_eq!(
            j.linux_swap.is_some(),
            !matches!(self, Self::AbandonedPrepared)
        );
        let has_staging = matches!(
            self,
            Self::Update | Self::RolledBack | Self::AbandonedStaged
        );
        assert_eq!(stage_paths(fx).map(|path| path.exists()), [has_staging; 2]);
    }

    fn live<'a>(self, a: &'a Pkg, b: &'a Pkg) -> &'a Pkg {
        match self {
            Self::Fresh | Self::Update => b,
            _ => a,
        }
    }
}

fn inst(fx: &Fx, target: CliTarget) -> Installer {
    Installer::for_target(fx.roots.clone(), Box::new(Shared(fx.probe.clone())), target)
        .with_clock(Box::new(Clock))
}

fn run(fx: &Fx, installer: &Installer, pkg: &Pkg) -> Result<InstallReport, InstallError> {
    let host = HostInfo {
        os_version: "6.8.0".into(),
        capabilities: vec![],
    };
    installer.install(&fx.store, &pkg.inputs(&host), &pkg.approval(), &pkg.exec())
}

fn build<'a>(fx: &'a Fx, target: CliTarget, version: &'a str) -> B<'a> {
    let mut b = B::new(fx, version);
    b.target = target;
    b.payload = Some(elf(target, false, format!("VERSION={version};").as_bytes()));
    b
}

fn put(data: &mut [u8], offset: usize, value: impl AsRef<[u8]>) {
    let bytes = value.as_ref();
    data[offset..offset + bytes.len()].copy_from_slice(bytes);
}

fn elf(target: CliTarget, pie: bool, body: &[u8]) -> Vec<u8> {
    let mut data = vec![0; CODE as usize];
    data.extend(body);
    let size = data.len() as u64;
    let addr = if pie { 0 } else { ADDR };
    put(&mut data, 0, b"\x7fELF\x02\x01\x01");
    put(&mut data, 16, (if pie { 3u16 } else { 2 }).to_le_bytes());
    put(
        &mut data,
        18,
        (if target == CliTarget::LinuxX64 {
            62u16
        } else {
            183
        })
        .to_le_bytes(),
    );
    put(&mut data, 20, 1u32.to_le_bytes());
    put(&mut data, 24, (addr + CODE).to_le_bytes());
    put(&mut data, 32, 64u64.to_le_bytes());
    put(&mut data, 52, 64u16.to_le_bytes());
    put(&mut data, 54, 56u16.to_le_bytes());
    put(&mut data, 56, (if pie { 2u16 } else { 1 }).to_le_bytes());
    put(&mut data, 64, 1u32.to_le_bytes());
    put(&mut data, 68, 5u32.to_le_bytes());
    put(&mut data, 80, addr.to_le_bytes());
    put(&mut data, 96, size.to_le_bytes());
    put(&mut data, 104, size.to_le_bytes());
    put(&mut data, 112, 4096u64.to_le_bytes());
    if pie {
        data.resize(data.len() + 16, 0); // one DT_NULL
        put(&mut data, 120, 2u32.to_le_bytes());
        put(&mut data, 128, size.to_le_bytes());
        put(&mut data, 152, 16u64.to_le_bytes());
    }
    data
}

pub(in crate::native_install) fn verify_legacy_archive_rejection(
    target: CliTarget,
    version: &str,
    archive_bytes: Vec<u8>,
    expected_member: &str,
) {
    let fx = Fx::new();
    let mut package = B::new(&fx, version).archive(archive_bytes);
    package.target = target;
    package.payload = Some(Vec::new());
    assert_eq!(
        run(&fx, &inst(&fx, target), &package.build()),
        Err(InstallError::Archive(
            archive::ArchiveError::UnexpectedMember(expected_member.into())
        ))
    );
    assert!(!fx.roots.install_dir.try_exists().unwrap());
    assert!(!fx.roots.deploy_dir.try_exists().unwrap());
    assert!(fx.probe.calls().is_empty());
}

fn ino(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().ino()
}

#[test]
fn signed_fresh_update_and_noop_for_both_architecture_fixtures() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let mut b = build(&fx, target, "2.0.0");
        b.payload = Some(elf(target, true, b"VERSION=2.0.0;"));
        let b = b.build();
        let inst = inst(&fx, target);
        assert_eq!(
            run(&fx, &inst, &a).unwrap().outcome,
            InstallOutcome::Installed
        );
        let original = ino(&fx.exe_path());
        let rep = run(&fx, &inst, &b).unwrap();
        assert_eq!(rep.outcome, InstallOutcome::Updated);
        assert_eq!(rep.receipt.body.plan_digest, *b.approval().plan_digest());
        assert_eq!(fx.receipt().unwrap(), rep.receipt);
        assert_eq!(fx.exe().unwrap(), b.binary);
        let meta = std::fs::metadata(fx.exe_path()).unwrap();
        assert_ne!(meta.ino(), original);
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (fx.roots.owner.uid, fx.roots.owner.gid, 0o755)
        );
        let snap = fx.snapshot();
        let rep = run(&fx, &inst, &b).unwrap();
        assert_eq!(rep.outcome, InstallOutcome::NoOp);
        assert_eq!(rep.execution, ExecutionObservation::NotObserved);
        assert_eq!(fx.snapshot(), snap);
        assert_eq!(ino(&fx.exe_path()), meta.ino());
        assert_eq!(fx.probe.calls(), vec![fx.exe_path(), fx.exe_path()]);
    }
}

#[test]
fn rejects_zero_entry_and_soname_in_otherwise_accepted_static_pie() {
    use super::super::elf::check_static_executable;

    for target in TARGETS {
        let arch = target.platform().1;
        let valid = elf(target, true, b"code");
        assert_eq!(check_static_executable(&valid, arch), Ok(()));

        let mut zero_entry = valid.clone();
        put(&mut zero_entry, 24, 0u64.to_le_bytes());
        assert_eq!(
            check_static_executable(&zero_entry, arch),
            Err("ELF has no entry point")
        );

        let mut soname = valid;
        let dynamic = soname.len() - 16;
        soname.resize(soname.len() + 16, 0);
        put(&mut soname, 152, 32u64.to_le_bytes());
        put(&mut soname, dynamic, 7u64.to_le_bytes()); // DT_RELA
        assert_eq!(check_static_executable(&soname, arch), Ok(()));
        put(&mut soname, dynamic, 14u64.to_le_bytes()); // DT_SONAME, still DT_NULL-terminated
        assert_eq!(
            check_static_executable(&soname, arch),
            Err("ELF declares a shared library SONAME")
        );
    }
}

#[test]
fn validates_elf_program_and_section_ranges() {
    use super::super::elf::check_static_executable;

    for target in TARGETS {
        let arch = target.platform().1;
        let mut image = elf(target, true, b"code");
        assert_eq!(check_static_executable(&image, arch), Ok(()));
        for len in 0..image.len() {
            assert!(
                check_static_executable(&image[..len], arch).is_err(),
                "prefix {len}"
            );
        }

        let shoff = image.len();
        let section = shoff + 64; // SHT_NULL followed by a file-backed section
        image.resize(shoff + 128, 0);
        put(&mut image, 40, (shoff as u64).to_le_bytes());
        put(&mut image, 58, 64u16.to_le_bytes());
        put(&mut image, 60, 2u16.to_le_bytes());
        put(&mut image, section + 4, 1u32.to_le_bytes()); // SHT_PROGBITS
        put(&mut image, section + 24, CODE.to_le_bytes());
        put(&mut image, section + 32, 4u64.to_le_bytes());
        assert_eq!(check_static_executable(&image, arch), Ok(()));
        assert!(check_static_executable(&image[..image.len() - 1], arch).is_err());

        for (offset, value) in [
            (32, u64::MAX),                     // program table overflow
            (40, u64::MAX),                     // section table overflow
            (128, u64::MAX),                    // non-load segment overflow
            (section + 24, u64::MAX),           // section offset overflow
            (section + 32, image.len() as u64), // section extends beyond EOF
        ] {
            let mut bad = image.clone();
            put(&mut bad, offset, value.to_le_bytes());
            assert_eq!(
                check_static_executable(&bad, arch),
                Err("ELF range extends beyond the executable"),
                "offset {offset}"
            );
        }

        let mut bad = image.clone();
        put(&mut bad, 60, 0xff00u16.to_le_bytes());
        assert_eq!(
            check_static_executable(&bad, arch),
            Err("invalid ELF section header table")
        );
        put(&mut bad, 40, 0u64.to_le_bytes());
        assert_eq!(
            check_static_executable(&bad, arch),
            Err("ELF section counts without a section header table")
        );

        put(&mut image, section + 4, 8u32.to_le_bytes()); // SHT_NOBITS occupies no file range
        put(&mut image, section + 32, u64::MAX.to_le_bytes());
        assert_eq!(check_static_executable(&image, arch), Ok(()));

        let mut exec = elf(target, false, b"code");
        put(&mut exec, 104, u64::MAX.to_le_bytes());
        assert_eq!(
            check_static_executable(&exec, arch),
            Err("invalid ELF load segment size or address")
        );
        put(&mut exec, 104, 4096u64.to_le_bytes());
        put(&mut exec, 24, (ADDR + CODE + 4).to_le_bytes());
        assert_eq!(
            check_static_executable(&exec, arch),
            Err("ELF entry is outside executable file-backed load segments")
        );
        put(&mut exec, 24, (ADDR + CODE).to_le_bytes());
        put(&mut exec, 68, 4u32.to_le_bytes()); // PF_R without PF_X
        assert_eq!(
            check_static_executable(&exec, arch),
            Err("ELF entry is outside executable file-backed load segments")
        );
    }
}

#[test]
fn invalid_elf_archive_trust_and_plan_are_rejected_before_any_probe() {
    for (target, wrong) in [(TARGETS[0], TARGETS[1]), (TARGETS[1], TARGETS[0])] {
        let fx = Fx::new();
        let inst = inst(&fx, target);
        for (pie, offset, value) in [
            (false, 24, ADDR + 4096), // entry outside file-backed segment
            (false, 32, u64::MAX),    // out-of-bounds header table
            (false, 96, u64::MAX),    // overflowing segment
            (false, 104, 1),          // file size exceeds memory size
            (false, 112, 3),          // invalid alignment
            (true, 120, 3),           // PT_INTERP
            (true, 192, 1),           // DT_NEEDED
            (true, 192, 0x7fff_ffff), // DT_FILTER
        ] {
            let mut b = build(&fx, target, "1.0.0");
            let mut bad = elf(target, pie, &[b'x'; 16]);
            if offset == 120 {
                put(&mut bad, offset, (value as u32).to_le_bytes());
            } else {
                put(&mut bad, offset, value.to_le_bytes());
            }
            b.payload = Some(bad);
            assert!(
                matches!(run(&fx, &inst, &b.build()), Err(InstallError::Elf(_))),
                "offset {offset}"
            );
        }
        let mut b = build(&fx, target, "1.0.0");
        b.payload = Some(elf(wrong, false, b"wrong architecture"));
        assert!(matches!(
            run(&fx, &inst, &b.build()),
            Err(InstallError::Elf(_))
        ));
        assert!(matches!(
            run(&fx, &inst, &build(&fx, wrong, "1.0.0").build()),
            Err(InstallError::Unsupported(_))
        ));
        let good = build(&fx, target, "1.0.0").build();
        let mut crc = good.archive.clone();
        let n = crc.len();
        crc[n - 8] ^= 1;
        let mut trailing = good.archive.clone();
        trailing.extend(b"extra gzip data");
        let mut second = good.archive.clone();
        second.extend(good.archive.clone());
        let mut hidden = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(good.archive.as_slice()),
            &mut hidden,
        )
        .unwrap();
        hidden.extend(b"not tar padding");
        for bad in [
            crc,
            trailing,
            second,
            tarball::gzip(&hidden),
            tarball::build(&[("../kanade", b'0', 0o755, "", &good.binary)]),
            tarball::build(&[("kanade", b'2', 0o755, "other", b"")]),
        ] {
            assert!(matches!(
                run(
                    &fx,
                    &inst,
                    &build(&fx, target, "1.0.0").archive(bad).build()
                ),
                Err(InstallError::Archive(_))
            ));
        }
        let mut wrong_plan = build(&fx, target, "2.0.0").build();
        wrong_plan.approved_op = good.op.clone();
        assert!(matches!(
            run(&fx, &inst, &wrong_plan),
            Err(InstallError::Approval(_))
        ));
        let untrusted = build(&fx, target, "1.0.0").signer(key(3)).build();
        assert!(matches!(
            run(&fx, &inst, &untrusted),
            Err(InstallError::Admission(_))
        ));
        assert!(!fx.roots.deploy_dir.exists());
        assert!(fx.probe.calls().is_empty());
    }
}

#[test]
fn refuses_explicit_adoption_even_when_the_install_path_is_empty_or_managed() {
    for target in TARGETS {
        let fx = Fx::new();
        let installer = inst(&fx, target);
        let initial = build(&fx, target, "1.0.0").build();
        let adopt = build(&fx, target, "2.0.0")
            .adopt(ExistingObservation {
                sha256: ArtifactSha256::of(&initial.binary),
                version: "1.0.0".into(),
                uid: fx.roots.owner.uid,
                gid: fx.roots.owner.gid,
                mode: INSTALL_MODE,
            })
            .build();
        for managed in [false, true] {
            if managed {
                run(&fx, &installer, &initial).unwrap();
            }
            let snapshot = fx.snapshot();
            let host = HostInfo {
                os_version: "6.8.0".into(),
                capabilities: vec![],
            };
            let err = installer
                .install(
                    &fx.store,
                    &adopt.inputs(&host),
                    &initial.approval(),
                    &adopt.exec(),
                )
                .unwrap_err();
            assert!(
                matches!(err, InstallError::Admission(msg) if msg.contains("adopt_existing_cli"))
            );
            assert_eq!(fx.snapshot(), snapshot);
        }
        assert_eq!(fx.probe.calls(), vec![fx.exe_path()]);
    }
}

#[test]
fn committed_cleanup_retains_a_substituted_staging_inode() {
    for target in TARGETS {
        let fx = Fx::new();
        let installer = inst(&fx, target);
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &installer, &a).unwrap();
        let interrupted = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| {
            if p == Point::AfterPhase(Phase::Committed) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        }))));
        assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
        let [staged, receipt_tmp] = stage_paths(&fx);
        let receipt_ino = ino(&receipt_tmp);
        let replacement = staged.with_extension("foreign");
        let id = {
            let _lock = operator_lock(&fx);
            std::fs::copy(&staged, &replacement).unwrap();
            let id = ino(&replacement);
            assert_ne!(id, ino(&staged));
            std::fs::rename(&replacement, &staged).unwrap();
            id
        };
        let journal = journal_bytes(&fx);
        assert_eq!(
            inst(&fx, target).recover_linux(),
            Err(InstallError::StagingConflict(BIN_TMP.into()))
        );
        let noop = run(&fx, &inst(&fx, target), &b).unwrap();
        assert_eq!(noop.outcome, InstallOutcome::NoOp);
        assert!(noop.staging_cleanup.unwrap().contains(BIN_TMP));
        assert_eq!(journal_bytes(&fx), journal);
        assert_eq!(ino(&staged), id);
        assert_eq!(ino(&receipt_tmp), receipt_ino);
        assert_eq!(fx.exe().unwrap(), b.binary);
        assert_eq!(
            fx.receipt().unwrap().body.identity.version().as_str(),
            "2.0.0"
        );
    }
}

#[test]
fn refuses_unmanaged_symlink_receipt_only_and_wrong_target_pairs() {
    for target in TARGETS {
        let fx = Fx::new();
        let pkg = build(&fx, target, "1.0.0").build();
        let inst = inst(&fx, target);
        std::fs::create_dir(&fx.roots.install_dir).unwrap();
        std::fs::write(fx.exe_path(), &pkg.binary).unwrap();
        let id = ino(&fx.exe_path());
        assert!(matches!(
            run(&fx, &inst, &pkg),
            Err(InstallError::UnmanagedExisting(_))
        ));
        assert_eq!(ino(&fx.exe_path()), id);
        assert_eq!(fx.exe().unwrap(), pkg.binary);
        std::fs::remove_file(fx.exe_path()).unwrap();
        symlink("elsewhere", fx.exe_path()).unwrap();
        assert!(matches!(
            run(&fx, &inst, &pkg),
            Err(InstallError::ForeignPath(_))
        ));
        assert_eq!(
            std::fs::read_link(fx.exe_path()).unwrap(),
            Path::new("elsewhere")
        );
        assert!(fx.probe.calls().is_empty());
        std::fs::remove_file(fx.exe_path()).unwrap();
        let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
        let mut old = run(&fx, &inst, &pkg).unwrap().receipt.body;
        old.identity = identity_for("1.0.0", CliTarget::MacosArm64);
        std::fs::write(&receipt, Receipt::new(old).to_bytes()).unwrap();
        assert!(matches!(run(&fx, &inst, &pkg), Err(InstallError::Drift(_))));
        std::fs::remove_file(fx.exe_path()).unwrap();
        assert!(matches!(
            run(&fx, &inst, &pkg),
            Err(InstallError::Inconsistent(_))
        ));
        assert_eq!(fx.probe.calls(), vec![fx.exe_path()]);
    }
}

#[test]
fn every_install_checkpoint_recovers_without_roll_forward() {
    for target in TARGETS {
        for update in [false, true] {
            let phases = [
                Phase::Prepared,
                Phase::Staged,
                Phase::BackedUp,
                Phase::Swapping,
                Phase::Swapped,
                Phase::ReceiptWritten,
                Phase::Committed,
            ];
            for point in phases
                .into_iter()
                .filter(|&p| update || p != Phase::BackedUp)
                .flat_map(|p| [Point::BeforePhase(p), Point::AfterPhase(p)])
                .chain(update.then_some(Point::BackupWrite))
                .chain([
                    Point::StageWrite,
                    Point::Swap,
                    Point::ReceiptWrite,
                    Point::AfterReceiptSwap,
                ])
            {
                let fx = Fx::new();
                let installer = inst(&fx, target);
                let a = build(&fx, target, "1.0.0").build();
                let b = build(&fx, target, "2.0.0").build();
                if update {
                    run(&fx, &installer, &a).unwrap();
                }
                let (old, receipt, id) = (
                    fx.exe(),
                    fx.receipt_raw(),
                    update.then(|| ino(&fx.exe_path())),
                );
                let interrupted =
                    inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                        if p == point {
                            Fault::Crash
                        } else {
                            Fault::Pass
                        }
                    }))));
                assert_eq!(
                    run(&fx, &interrupted, &b),
                    Err(InstallError::Interrupted),
                    "{point:?}"
                );
                let probes = fx.probe.calls();
                fx.trust(&[], &[&fx.publisher], 2);
                inst(&fx, target).recover_linux().unwrap();
                assert_clean(&fx);
                if point == Point::BeforePhase(Phase::Staged) {
                    let j = fx.journal().unwrap();
                    assert_eq!(j.phase, Phase::Abandoned);
                    assert_eq!(j.recovery_attempts, 0);
                    assert!(j.linux_swap.is_none());
                }
                assert_eq!(fx.probe.calls(), probes, "{point:?}");
                if point == Point::AfterPhase(Phase::Committed) {
                    assert_eq!(fx.exe().unwrap(), b.binary);
                    assert_eq!(
                        fx.receipt().unwrap().body.identity.version().as_str(),
                        "2.0.0"
                    );
                } else {
                    assert_eq!(fx.exe(), old, "{point:?}");
                    assert_eq!(fx.receipt_raw(), receipt, "{point:?}");
                    if let Some(id) = id {
                        assert_eq!(ino(&fx.exe_path()), id);
                    }
                }
                assert_eq!(
                    inst(&fx, target).recover_linux().unwrap(),
                    None,
                    "{point:?}"
                );
            }
        }
    }
}

#[test]
fn rollback_restarts_with_same_binary_digest_and_restores_both_inodes() {
    for target in TARGETS {
        for checkpoint in [
            Point::BeforePhase(Phase::RollingBack),
            Point::AfterPhase(Phase::RollingBack),
            Point::RestoreSwap,
            Point::AfterRestoreSwap,
            Point::RestoreReceipt,
            Point::BeforePhase(Phase::RolledBack),
            Point::AfterPhase(Phase::RolledBack),
        ] {
            let fx = Fx::new();
            let a = build(&fx, target, "1.0.0").build();
            // Same executable/different tar bytes triggers an update, not No-op.
            let b = build(&fx, target, "1.0.0")
                .archive(tarball::build(&[("kanade", b'0', 0o700, "", &a.binary)]))
                .build();
            run(&fx, &inst(&fx, target), &a).unwrap();
            let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
            let old = (ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw());
            let interrupted =
                inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| match p {
                    Point::AfterReceiptSwap => Fault::Errno(ENOSPC),
                    p if p == checkpoint => Fault::Crash,
                    _ => Fault::Pass,
                }))));
            assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
            inst(&fx, target).recover_linux().unwrap();
            assert_eq!(
                (ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw()),
                old,
                "{checkpoint:?}"
            );
        }
    }
}

#[test]
fn rollback_restores_live_pair_when_journal_cannot_be_written() {
    for target in TARGETS {
        for after_receipt in [false, true] {
            let fx = Fx::new();
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            let installer = inst(&fx, target);
            run(&fx, &installer, &a).unwrap();
            let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
            let old = (ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw());
            let blocker = fx.roots.deploy_dir.join("cli.journal.json.tmp");
            let tmp = blocker.clone();
            fx.probe.fail_when(move |_| !after_receipt);
            let failing = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                if (!after_receipt && p == Point::BeforePhase(Phase::RollingBack))
                    || (after_receipt && p == Point::AfterReceiptSwap)
                {
                    std::fs::create_dir(&tmp).unwrap();
                    if after_receipt {
                        return Fault::Errno(ENOSPC);
                    }
                }
                Fault::Pass
            }))));
            assert!(matches!(
                run(&fx, &failing, &b),
                Err(InstallError::RolledBack { cause }) if cause.contains("staging cleanup pending")
            ));
            assert_eq!((ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw()), old);
            assert_eq!(fx.journal().unwrap().phase, Phase::Swapped);
            assert!(fx.backup("kanade.prev").is_some());
            assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
            std::fs::remove_dir(blocker).unwrap();
            installer.recover_linux().unwrap();
            assert_eq!((ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw()), old);
            assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
            assert!(fx.staging_entries().is_empty());
        }
    }
}

#[test]
fn pre_swap_cleanup_retains_same_bytes_on_an_unidentified_inode() {
    for target in TARGETS {
        for receipt in [false, true] {
            let fx = Fx::new();
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            let installer = inst(&fx, target);
            run(&fx, &installer, &a).unwrap();
            let interrupted = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| {
                if p == Point::AfterPhase(Phase::Staged) {
                    Fault::Crash
                } else {
                    Fault::Pass
                }
            }))));
            assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
            let path = if receipt {
                fx.roots.deploy_dir.join("cli.receipt.json.tmp")
            } else {
                fx.roots.install_dir.join(STAGING_DIR).join("kanade.new")
            };
            let replacement = path.with_extension("foreign");
            let id = {
                let _lock = operator_lock(&fx);
                std::fs::copy(&path, &replacement).unwrap();
                assert_ne!(ino(&path), ino(&replacement));
                let id = ino(&replacement);
                std::fs::rename(&replacement, &path).unwrap();
                id
            };
            let before = fx.snapshot();
            let name = if receipt { RCPT_TMP } else { BIN_TMP };
            assert_eq!(
                inst(&fx, target).recover_linux(),
                Err(InstallError::StagingConflict(name.into()))
            );
            let j = fx.journal().unwrap();
            assert_eq!(j.phase, Phase::Abandoned);
            assert_eq!(j.recovery_attempts, 0);
            let journal = journal_bytes(&fx);
            assert_eq!(
                inst(&fx, target).recover_linux(),
                Err(InstallError::StagingConflict(name.into()))
            );
            assert_eq!(journal_bytes(&fx), journal);
            assert_eq!(ino(&path), id);
            assert_eq!(fx.snapshot(), before);
        }
    }
}

#[test]
fn failed_installed_probe_rolls_back_a_fresh_install_and_an_update() {
    for target in TARGETS {
        for update in [false, true] {
            let fx = Fx::new();
            let installer = inst(&fx, target);
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            if update {
                run(&fx, &installer, &a).unwrap();
            }
            let old = (fx.exe(), fx.receipt_raw());
            fx.probe.fail_when(|_| true);
            assert!(matches!(
                run(&fx, &installer, &b),
                Err(InstallError::RolledBack { .. })
            ));
            assert_eq!((fx.exe(), fx.receipt_raw()), old);
            assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
            assert_eq!(fx.probe.calls().len(), if update { 2 } else { 1 });
        }
    }
}

#[test]
fn unexpected_inode_just_before_restore_is_not_moved() {
    let fx = Fx::new();
    let target = TARGETS[0];
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let path = fx.exe_path();
    let replacement = path.with_extension("replacement");
    std::fs::write(&replacement, &b.binary).unwrap();
    std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755)).unwrap();
    let foreign = ino(&replacement);
    let fault = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| match p {
        Point::ReceiptWrite => Fault::Errno(ENOSPC),
        Point::RestoreSwap => {
            std::fs::rename(&replacement, &path).unwrap();
            Fault::Pass
        }
        _ => Fault::Pass,
    }))));
    assert!(matches!(
        run(&fx, &fault, &b),
        Err(InstallError::RecoveryRequired(_))
    ));
    assert_eq!(ino(&fx.exe_path()), foreign);
    assert_eq!(
        fx.receipt().unwrap().body.identity.version().as_str(),
        "1.0.0"
    );
    assert_eq!(fx.backup("kanade.prev").unwrap(), a.binary);
}

#[test]
fn same_bytes_in_a_foreign_inode_freeze_interrupted_fresh_install() {
    for target in TARGETS {
        let fx = Fx::new();
        let pkg = build(&fx, target, "1.0.0").build();
        let interrupted = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|point| {
            if point == Point::AfterPhase(Phase::Swapped) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        }))));
        assert_eq!(run(&fx, &interrupted, &pkg), Err(InstallError::Interrupted));
        assert_eq!(fx.journal().unwrap().phase, Phase::Swapped);
        assert!(fx.receipt_raw().is_none());
        let path = fx.exe_path();
        let copy = path.with_extension("external");
        std::fs::copy(&path, &copy).unwrap();
        let foreign = ino(&copy);
        assert_ne!(ino(&path), foreign);
        std::fs::rename(copy, &path).unwrap();

        let installer = inst(&fx, target);
        let probes = fx.probe.calls();
        for _ in 0..2 {
            assert!(matches!(
                installer.recover_linux(),
                Err(InstallError::RecoveryRequired(_))
            ));
            assert_eq!(fx.journal().unwrap().phase, Phase::RecoveryRequired);
            assert_eq!(ino(&path), foreign);
            assert_eq!(fx.exe().unwrap(), pkg.binary);
            assert!(fx.receipt_raw().is_none());
            assert_eq!(fx.probe.calls(), probes);
        }
    }
}

#[test]
fn standalone_recovery_never_opens_production_paths() {
    let fx = Fx::new();
    let mut roots = fx.roots.clone();
    roots.install_dir = PathBuf::from(PRODUCTION_INSTALL_DIR);
    let installer = Installer::new_linux(roots);
    assert!(matches!(
        installer.recover_linux(),
        Err(InstallError::UnsafeRoot(_))
    ));
    assert!(!fx.roots.deploy_dir.exists());
}

#[test]
fn frozen_state_preserves_evidence_on_wrong_target_drift_and_failed_restore() {
    for target in TARGETS {
        for failure in ["replace binary", "replace receipt", "backup", "restore"] {
            let fx = Fx::new();
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            let wrong = TARGETS.into_iter().find(|&t| t != target).unwrap();
            run(&fx, &inst(&fx, target), &a).unwrap();
            let interrupted = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| {
                if p == Point::AfterPhase(Phase::ReceiptWritten) {
                    Fault::Crash
                } else {
                    Fault::Pass
                }
            }))));
            assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
            let j = fx.journal().unwrap();
            assert!(matches!(
                inst(&fx, wrong).recover_linux(),
                Err(InstallError::RecoveryRequired(_))
            ));
            assert_eq!(fx.journal().unwrap(), j);
            if failure.starts_with("replace") {
                let (path, mode) = if failure == "replace binary" {
                    (fx.exe_path(), 0o755)
                } else {
                    (fx.roots.deploy_dir.join(RECEIPT_NAME), 0o600)
                };
                let identical = path.with_extension("foreign");
                std::fs::copy(&path, &identical).unwrap();
                std::fs::set_permissions(&identical, std::fs::Permissions::from_mode(mode))
                    .unwrap();
                assert_ne!(ino(&path), ino(&identical));
                std::fs::rename(&identical, path).unwrap();
            } else if failure == "backup" {
                std::fs::write(
                    fx.roots
                        .deploy_dir
                        .join(BACKUP_DIR)
                        .join("cli.receipt.prev.json"),
                    b"tampered",
                )
                .unwrap();
            }
            let snapshot = fx.snapshot();
            let recover = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                if failure == "restore" && p == Point::RestoreSwap {
                    Fault::Errno(libc::EIO)
                } else {
                    Fault::Pass
                }
            }))));
            assert!(
                matches!(
                    recover.recover_linux(),
                    Err(InstallError::RecoveryRequired(_))
                ),
                "{failure}"
            );
            assert_eq!(fx.journal().unwrap().phase, Phase::RecoveryRequired);
            assert_eq!(fx.snapshot(), snapshot);
            assert!(matches!(
                inst(&fx, target).recover_linux(),
                Err(InstallError::RecoveryRequired(_))
            ));
        }
    }
}

#[test]
fn native_flock_blocks_install_and_recovery_and_posix_acls_are_refused() {
    let fx = Fx::new();
    let target = CliTarget::LinuxX64;
    let pkg = build(&fx, target, "1.0.0").build();
    let installer = inst(&fx, target).with_lock_wait(Duration::ZERO);
    let d = Dir::open_absolute(&fx.roots.deploy_dir, Some(0o700), fx.roots.owner).unwrap();
    let lock = FileLock::acquire(&d, LOCK_NAME, fx.roots.owner, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!(run(&fx, &installer, &pkg), Err(InstallError::LockTimeout));
    assert_eq!(installer.recover_linux(), Err(InstallError::LockTimeout));
    drop(lock);
    run(&fx, &installer, &pkg).unwrap();
    for (path, attr, extended) in [
        (fx.base.clone(), c"system.posix_acl_default", false),
        (
            fx.roots.install_dir.clone(),
            c"system.posix_acl_access",
            true,
        ),
        (fx.exe_path(), c"system.posix_acl_access", true),
        (fx.exe_path(), c"system.posix_acl_access", false),
    ] {
        let fd = std::fs::File::open(&path).unwrap();
        let mode = fd.metadata().unwrap().mode() as u16;
        let perms = [(mode >> 6) & 7, (mode >> 3) & 7, mode & 7];
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, perms[0], u32::MAX),
            (2, 4, fx.roots.owner.uid ^ 1),
            (4, perms[1], u32::MAX),
            (16, perms[1], u32::MAX),
            (32, perms[2], u32::MAX),
        ] {
            if extended || !matches!(tag, 2 | 16) {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
        }
        // SAFETY: descriptor, name, and ACL bytes stay live for the call.
        let rc = unsafe {
            libc::fsetxattr(
                fd.as_raw_fd(),
                attr.as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(
            rc,
            0,
            "ACL was not set: {}",
            std::io::Error::last_os_error()
        );
        // Linux folds a mode-equivalent access ACL into the file mode.
        if !extended && path == fx.exe_path() {
            assert_eq!(
                run(&fx, &installer, &pkg).unwrap().outcome,
                InstallOutcome::NoOp
            );
        } else {
            let err = run(&fx, &installer, &pkg).unwrap_err();
            assert!(
                err.to_string().contains("POSIX access or default ACL"),
                "{err}"
            );
            // SAFETY: descriptor and name remain live.
            assert_eq!(
                unsafe { libc::fremovexattr(fd.as_raw_fd(), attr.as_ptr()) },
                0
            );
        }
    }
    assert_eq!(fx.probe.calls(), vec![fx.exe_path()]);
}

#[test]
fn terminal_recovery_cleans_each_phase_without_changing_live_or_journal() {
    for terminal in Terminal::ALL {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        terminal.crash(&fx, &a, &b);
        let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
        let pair = (
            fx.exe(),
            fx.receipt_raw(),
            ino(&fx.exe_path()),
            ino(&receipt),
        );
        let journal = journal_bytes(&fx);
        assert_eq!(pair.0.as_ref(), Some(&terminal.live(&a, &b).binary));
        for _ in 0..2 {
            assert_eq!(inst(&fx, TARGETS[0]).recover_linux(), Ok(None));
            assert_clean(&fx);
            assert_eq!(
                (
                    fx.exe(),
                    fx.receipt_raw(),
                    ino(&fx.exe_path()),
                    ino(&receipt)
                ),
                pair
            );
            assert_eq!(journal_bytes(&fx), journal);
        }
    }
}

#[test]
fn failed_partial_staging_or_metadata_can_be_recovered_by_prepared_intent() {
    for (name, idx) in [(BIN_TMP, 0), (RCPT_TMP, 1)] {
        for failure in [
            Point::PartialStageWrite(name),
            Point::AfterStageCreate(name),
        ] {
            let fx = Fx::new();
            let pkg = build(&fx, TARGETS[0], "1.0.0").build();
            let installer = faulted(&fx, TARGETS[0], move |p| {
                if p == failure || p == Point::UnlinkStaging(name) {
                    Fault::Errno(ENOSPC)
                } else {
                    Fault::Pass
                }
            });
            let err = run(&fx, &installer, &pkg).unwrap_err();
            assert!(matches!(err, InstallError::Io { step, .. } if step == format!("{failure:?}")));
            let j = fx.journal().unwrap();
            assert_eq!(j.phase, Phase::Prepared);
            assert!(j.linux_swap.is_none());
            let staged = stage_paths(&fx);
            let metadata = staged[idx].metadata().unwrap();
            assert_eq!(
                metadata.len() > 0,
                failure == Point::PartialStageWrite(name)
            );
            if failure == Point::AfterStageCreate(name) {
                assert_eq!(metadata.mode() & 0o111, 0, "not chmod'd executable");
            }
            assert!(inst(&fx, TARGETS[0]).recover_linux().unwrap().is_some());
            assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
            assert_clean(&fx);
            assert_eq!(
                run(&fx, &inst(&fx, TARGETS[0]), &pkg).unwrap().outcome,
                InstallOutcome::Installed
            );
        }
    }
}

#[test]
fn commit_cleanup_failure_reports_success_and_retries_before_next_install() {
    for point in [
        Point::UnlinkStaging(BIN_TMP),
        Point::UnlinkStaging(RCPT_TMP),
        Point::SyncStagingCleanup(BIN_TMP),
        Point::SyncStagingCleanup(RCPT_TMP),
    ] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        let c = build(&fx, TARGETS[0], "3.0.0").build();
        run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
        let committed = AtomicBool::new(false);
        let failing = faulted(&fx, TARGETS[0], move |p| {
            if p == Point::AfterPhase(Phase::Committed) {
                committed.store(true, Ordering::Relaxed);
            }
            if p == point && committed.load(Ordering::Relaxed) {
                Fault::Errno(ENOSPC)
            } else {
                Fault::Pass
            }
        });
        let result = run(&fx, &failing, &b);
        let report = result.as_ref().unwrap();
        assert_eq!(report.outcome, InstallOutcome::Updated);
        assert!(
            report
                .staging_cleanup
                .as_ref()
                .unwrap()
                .contains(&format!("{point:?}"))
        );
        let record = serde_json::to_value(ResultRecord::from_result(&result)).unwrap();
        assert_eq!(
            record["staging_cleanup"],
            *report.staging_cleanup.as_ref().unwrap()
        );
        let journal = journal_bytes(&fx);
        assert_eq!(fx.journal().unwrap().phase, Phase::Committed);

        let retry_point = match point {
            Point::UnlinkStaging(_) => point,
            // Both names are already gone, but sync must still be retried.
            _ => Point::SyncStagingCleanup(RCPT_TMP),
        };
        let retry_failure = || {
            faulted(&fx, TARGETS[0], move |p| {
                if p == retry_point {
                    Fault::Errno(ENOSPC)
                } else {
                    Fault::Pass
                }
            })
        };
        assert!(matches!(
            retry_failure().recover_linux(),
            Err(InstallError::StagingPending(_))
        ));
        let report = run(&fx, &retry_failure(), &b).unwrap();
        assert_eq!(report.outcome, InstallOutcome::NoOp);
        assert!(report.staging_cleanup.is_some());
        assert!(matches!(
            run(&fx, &retry_failure(), &c),
            Err(InstallError::StagingPending(_))
        ));
        assert_eq!(journal_bytes(&fx), journal);
        assert_eq!(fx.exe().unwrap(), b.binary);
        if matches!(point, Point::UnlinkStaging(_)) {
            inst(&fx, TARGETS[0]).recover_linux().unwrap();
            assert_clean(&fx);
        }
        assert_eq!(
            run(&fx, &inst(&fx, TARGETS[0]), &c).unwrap().outcome,
            InstallOutcome::Updated
        );
        assert_clean(&fx);
    }
}

#[test]
fn rollback_cleanup_failure_preserves_rollback_result_and_terminal_journal() {
    for point in [
        Point::UnlinkStaging(BIN_TMP),
        Point::SyncStagingCleanup(RCPT_TMP),
    ] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
        let old = (ino(&fx.exe_path()), fx.receipt_raw());
        let rolled_back = AtomicBool::new(false);
        let failing = faulted(&fx, TARGETS[0], move |p| {
            if p == Point::AfterPhase(Phase::RolledBack) {
                rolled_back.store(true, Ordering::Relaxed);
            }
            if p == Point::AfterReceiptSwap || (p == point && rolled_back.load(Ordering::Relaxed)) {
                Fault::Errno(ENOSPC)
            } else {
                Fault::Pass
            }
        });
        let err = run(&fx, &failing, &b).unwrap_err();
        assert!(
            matches!(&err, InstallError::RolledBack { cause }
                if cause.contains("AfterReceiptSwap") && cause.contains(&format!("{point:?}"))),
            "{err:?}"
        );
        assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
        let journal = journal_bytes(&fx);
        assert_eq!(inst(&fx, TARGETS[0]).recover_linux(), Ok(None));
        assert_clean(&fx);
        assert_eq!(journal_bytes(&fx), journal);
        assert_eq!((ino(&fx.exe_path()), fx.receipt_raw()), old);
    }
}

#[test]
fn abandon_persist_retries_do_not_consume_recovery_attempts() {
    for phase in [Phase::Prepared, Phase::Staged, Phase::BackedUp] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
        let interrupted = faulted(&fx, TARGETS[0], move |p| {
            if p == Point::AfterPhase(phase) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        });
        assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
        let journal = journal_bytes(&fx);
        for _ in 0..3 {
            let failing = faulted(&fx, TARGETS[0], |p| {
                if p == Point::BeforePhase(Phase::Abandoned) {
                    Fault::Errno(ENOSPC)
                } else {
                    Fault::Pass
                }
            });
            assert!(matches!(
                failing.recover_linux(),
                Err(InstallError::StagingPending(_))
            ));
            assert_eq!(journal_bytes(&fx), journal);
            assert_eq!(fx.journal().unwrap().recovery_attempts, 0);
        }
        assert!(inst(&fx, TARGETS[0]).recover_linux().unwrap().is_some());
        assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
        assert_clean(&fx);
    }
}

#[test]
fn terminal_conflicts_block_updates_but_not_verified_noop() {
    for terminal in Terminal::ALL {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        terminal.crash(&fx, &a, &b);
        inst(&fx, TARGETS[0]).recover_linux().unwrap();
        let journal = journal_bytes(&fx);
        let c = build(&fx, TARGETS[0], "3.0.0").build();
        for (path, name) in stage_paths(&fx).into_iter().zip([BIN_TMP, RCPT_TMP]) {
            for kind in ["file", "symlink", "directory"] {
                {
                    let _lock = operator_lock(&fx);
                    match kind {
                        "file" => std::fs::write(&path, b"operator data").unwrap(),
                        "symlink" => symlink("elsewhere", &path).unwrap(),
                        _ => std::fs::create_dir(&path).unwrap(),
                    }
                }
                let inode = path.symlink_metadata().unwrap().ino();
                let conflict = InstallError::StagingConflict(name.into());
                assert_eq!(inst(&fx, TARGETS[0]).recover_linux(), Err(conflict.clone()));
                assert_eq!(run(&fx, &inst(&fx, TARGETS[0]), &c), Err(conflict));
                let result = run(&fx, &inst(&fx, TARGETS[0]), terminal.live(&a, &b)).unwrap();
                assert_eq!(result.outcome, InstallOutcome::NoOp);
                assert!(result.staging_cleanup.unwrap().contains(name));
                assert_eq!(journal_bytes(&fx), journal);
                assert_eq!(path.symlink_metadata().unwrap().ino(), inode);
                let _lock = operator_lock(&fx);
                match kind {
                    "file" => assert_eq!(std::fs::read(&path).unwrap(), b"operator data"),
                    "symlink" => {
                        assert_eq!(std::fs::read_link(&path).unwrap(), Path::new("elsewhere"))
                    }
                    _ => {}
                }
                if kind == "directory" {
                    std::fs::remove_dir(&path).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
            }
        }
        assert_eq!(
            run(&fx, &inst(&fx, TARGETS[0]), &c).unwrap().outcome,
            InstallOutcome::Updated
        );
    }
}

#[test]
fn terminal_cleanup_does_not_need_backup_install_or_staging_directory() {
    for missing in [None, Some(false), Some(true)] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        Terminal::Update.crash(&fx, &a, &b);
        let journal = journal_bytes(&fx);
        let [_, receipt_tmp] = stage_paths(&fx);
        {
            let _lock = operator_lock(&fx);
            std::fs::remove_dir_all(fx.roots.deploy_dir.join(BACKUP_DIR)).unwrap();
            if let Some(install) = missing {
                let dir = if install {
                    fx.roots.install_dir.clone()
                } else {
                    fx.roots.install_dir.join(STAGING_DIR)
                };
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
        assert!(receipt_tmp.exists());
        assert_eq!(inst(&fx, TARGETS[0]).recover_linux(), Ok(None));
        assert_clean(&fx);
        assert_eq!(journal_bytes(&fx), journal);
        assert!(!fx.roots.deploy_dir.join(BACKUP_DIR).exists());
        if missing.is_some() {
            assert!(!fx.roots.install_dir.join(STAGING_DIR).exists());
        }
        if missing != Some(true) {
            assert_eq!(
                run(&fx, &inst(&fx, TARGETS[0]), &b).unwrap().outcome,
                InstallOutcome::NoOp
            );
            assert!(!fx.roots.deploy_dir.join(BACKUP_DIR).exists());
        }
    }
}

#[test]
fn orphan_check_runs_after_plan_and_never_starts_prepared() {
    let fx = Fx::new();
    let a = build(&fx, TARGETS[0], "1.0.0").build();
    let b = build(&fx, TARGETS[0], "2.0.0").build();
    run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
    let jpath = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let journal = journal_bytes(&fx);
    let [staged, _] = stage_paths(&fx);
    {
        let _lock = operator_lock(&fx);
        std::fs::remove_file(&jpath).unwrap();
        std::fs::write(&staged, b"unattributable").unwrap();
    }
    let fault = || {
        faulted(&fx, TARGETS[0], |p| {
            assert_ne!(p, Point::BeforePhase(Phase::Prepared));
            Fault::Pass
        })
    };
    assert_eq!(
        run(&fx, &fault(), &b),
        Err(InstallError::StagingConflict(BIN_TMP.into()))
    );
    assert!(!jpath.exists());
    let noop = run(&fx, &fault(), &a).unwrap();
    assert_eq!(noop.outcome, InstallOutcome::NoOp);
    assert!(noop.staging_cleanup.unwrap().contains(BIN_TMP));
    assert_eq!(std::fs::read(&staged).unwrap(), b"unattributable");
    {
        let _lock = operator_lock(&fx);
        std::fs::write(&jpath, &journal).unwrap();
        std::fs::set_permissions(&jpath, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(
        run(&fx, &fault(), &b),
        Err(InstallError::StagingConflict(BIN_TMP.into()))
    );
    assert_eq!(journal_bytes(&fx), journal);
}

#[test]
fn cleanup_restarts_after_each_unlink_boundary_including_reappearing_names() {
    for (point, remaining) in [
        (Point::UnlinkStaging(RCPT_TMP), [false, true]),
        (Point::SyncStagingCleanup(BIN_TMP), [false, false]),
    ] {
        let fx = Fx::new();
        let pkg = build(&fx, TARGETS[0], "1.0.0").build();
        let staged = faulted(&fx, TARGETS[0], |p| {
            if p == Point::BeforePhase(Phase::Staged) {
                Fault::Crash
            } else {
                Fault::Pass
            }
        });
        assert_eq!(run(&fx, &staged, &pkg), Err(InstallError::Interrupted));
        let journal = journal_bytes(&fx);
        let paths = stage_paths(&fx);
        let contents = paths.each_ref().map(|path| std::fs::read(path).unwrap());
        let cleanup = faulted(&fx, TARGETS[0], move |p| {
            if p == point {
                Fault::Crash
            } else {
                Fault::Pass
            }
        });
        assert_eq!(cleanup.recover_linux(), Err(InstallError::Interrupted));
        assert_eq!(paths.each_ref().map(|path| path.exists()), remaining);
        assert_eq!(journal_bytes(&fx), journal);
        // Model a power loss that did not persist the unlinks. Prepared
        // attribution deliberately does not depend on inode identity.
        {
            let _lock = operator_lock(&fx);
            for ((path, bytes), survived) in paths.into_iter().zip(contents).zip(remaining) {
                if !survived {
                    std::fs::write(path, bytes).unwrap();
                }
            }
        }
        inst(&fx, TARGETS[0]).recover_linux().unwrap();
        assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
        assert_clean(&fx);
    }
}

#[test]
fn journal_rename_failure_uses_the_visible_phase_for_staging_attribution() {
    for (phase, failure) in [
        (Phase::Prepared, Point::BeforePhase(Phase::Staged)),
        (Phase::Staged, Point::AfterJournalRename(Phase::Staged)),
    ] {
        let fx = Fx::new();
        let pkg = build(&fx, TARGETS[0], "1.0.0").build();
        let installer = faulted(&fx, TARGETS[0], move |p| {
            if p == failure || p == Point::AfterJournalRename(Phase::Abandoned) {
                Fault::Errno(ENOSPC)
            } else {
                Fault::Pass
            }
        });
        assert!(
            matches!(run(&fx, &installer, &pkg), Err(InstallError::Io { step, .. }) if step == format!("{failure:?}"))
        );
        let terminal = fx.journal().unwrap();
        assert_eq!(terminal.phase, Phase::Abandoned);
        assert_eq!(terminal.linux_swap.is_some(), phase == Phase::Staged);
        assert_eq!(
            stage_paths(&fx).map(|path| path.exists()),
            [phase == Phase::Staged; 2]
        );
        let journal = journal_bytes(&fx);
        assert_eq!(inst(&fx, TARGETS[0]).recover_linux(), Ok(None));
        assert_eq!(journal_bytes(&fx), journal);
        assert_clean(&fx);
        assert_eq!(
            run(&fx, &inst(&fx, TARGETS[0]), &pkg).unwrap().outcome,
            InstallOutcome::Installed
        );
    }
}

#[test]
fn rollback_persist_failure_does_not_freeze_the_restored_pair() {
    for point in [
        Point::BeforePhase(Phase::RolledBack),
        Point::AfterJournalRename(Phase::RolledBack),
    ] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
        let pair = (ino(&fx.exe_path()), fx.receipt_raw());
        let installer = faulted(&fx, TARGETS[0], move |p| {
            if p == Point::AfterReceiptSwap || p == point {
                Fault::Errno(ENOSPC)
            } else {
                Fault::Pass
            }
        });
        assert!(
            matches!(run(&fx, &installer, &b), Err(InstallError::RolledBack { cause }) if cause.contains(&format!("{point:?}")))
        );
        assert_eq!((ino(&fx.exe_path()), fx.receipt_raw()), pair);
        assert_eq!(stage_paths(&fx).map(|path| path.exists()), [true; 2]);
        let rolling_back = point == Point::BeforePhase(Phase::RolledBack);
        assert_eq!(
            fx.journal().unwrap().phase,
            if rolling_back {
                Phase::RollingBack
            } else {
                Phase::RolledBack
            }
        );
        assert_eq!(
            inst(&fx, TARGETS[0]).recover_linux().unwrap().is_some(),
            rolling_back
        );
        assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
        assert_eq!(fx.journal().unwrap().recovery_attempts, 0);
        assert_eq!((ino(&fx.exe_path()), fx.receipt_raw()), pair);
        assert_clean(&fx);
    }
}

#[test]
fn repeated_rollback_persist_failure_does_not_exhaust_recovery() {
    for restore_attempt in [1, MAX_RECOVERY_ATTEMPTS] {
        let fx = Fx::new();
        let a = build(&fx, TARGETS[0], "1.0.0").build();
        let b = build(&fx, TARGETS[0], "2.0.0").build();
        run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
        let receipt = fx.roots.deploy_dir.join(RECEIPT_NAME);
        let original_pair = || (ino(&fx.exe_path()), ino(&receipt), fx.receipt_raw());
        let old = original_pair();
        let interrupted = faulted(&fx, TARGETS[0], |p| match p {
            Point::AfterReceiptSwap => Fault::Crash,
            _ => Fault::Pass,
        });
        assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));

        for _ in 1..restore_attempt {
            let crashing = faulted(&fx, TARGETS[0], |p| match p {
                Point::RestoreSwap => Fault::Crash,
                _ => Fault::Pass,
            });
            assert_eq!(crashing.recover_linux(), Err(InstallError::Interrupted));
        }
        for _ in 0..=MAX_RECOVERY_ATTEMPTS {
            let failing = faulted(&fx, TARGETS[0], |p| match p {
                Point::BeforePhase(Phase::RolledBack) => Fault::Errno(ENOSPC),
                _ => Fault::Pass,
            });
            assert!(matches!(
                failing.recover_linux(),
                Err(InstallError::StagingPending(_))
            ));
            assert_eq!(original_pair(), old);
            let j = fx.journal().unwrap();
            assert_eq!(j.phase, Phase::RollingBack);
            assert_eq!(j.recovery_attempts, restore_attempt);
        }
        assert!(inst(&fx, TARGETS[0]).recover_linux().unwrap().is_some());
        assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
        assert_eq!(fx.journal().unwrap().recovery_attempts, restore_attempt);
        assert_eq!(original_pair(), old);
        assert_clean(&fx);
    }
}

#[test]
fn repeated_crashes_before_restoration_still_exhaust_recovery() {
    let fx = Fx::new();
    let a = build(&fx, TARGETS[0], "1.0.0").build();
    let b = build(&fx, TARGETS[0], "2.0.0").build();
    run(&fx, &inst(&fx, TARGETS[0]), &a).unwrap();
    let interrupted = faulted(&fx, TARGETS[0], |p| match p {
        Point::AfterReceiptSwap => Fault::Crash,
        _ => Fault::Pass,
    });
    assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
    for attempt in 1..=MAX_RECOVERY_ATTEMPTS {
        let crashing = faulted(&fx, TARGETS[0], |p| match p {
            Point::RestoreSwap => Fault::Crash,
            _ => Fault::Pass,
        });
        assert_eq!(crashing.recover_linux(), Err(InstallError::Interrupted));
        assert_eq!(fx.journal().unwrap().recovery_attempts, attempt);
    }
    assert!(matches!(
        inst(&fx, TARGETS[0]).recover_linux(),
        Err(InstallError::RecoveryRequired(reason)) if reason.contains("recovery attempts exhausted")
    ));
    assert_eq!(fx.journal().unwrap().phase, Phase::RecoveryRequired);
    assert_eq!(fx.exe().unwrap(), b.binary);
    assert_eq!(
        fx.receipt().unwrap().body.identity.version().as_str(),
        "2.0.0"
    );
    assert_eq!(stage_paths(&fx).map(|path| path.exists()), [true; 2]);
}

#[test]
fn prepared_intent_refuses_symlink_or_directory_and_keeps_both_names() {
    for (idx, name) in [(0, BIN_TMP), (1, RCPT_TMP)] {
        for directory in [false, true] {
            let fx = Fx::new();
            let pkg = build(&fx, TARGETS[0], "1.0.0").build();
            let installer = faulted(&fx, TARGETS[0], |p| {
                if p == Point::BeforePhase(Phase::Staged) {
                    Fault::Crash
                } else {
                    Fault::Pass
                }
            });
            assert_eq!(run(&fx, &installer, &pkg), Err(InstallError::Interrupted));
            let paths = stage_paths(&fx);
            let other = ino(&paths[1 - idx]);
            {
                let _lock = operator_lock(&fx);
                std::fs::remove_file(&paths[idx]).unwrap();
                if directory {
                    std::fs::create_dir(&paths[idx]).unwrap();
                } else {
                    symlink("elsewhere", &paths[idx]).unwrap();
                }
            }
            let raw = journal_bytes(&fx);
            let blocked = paths[idx].symlink_metadata().unwrap().ino();
            assert_eq!(
                inst(&fx, TARGETS[0]).recover_linux(),
                Err(InstallError::StagingConflict(name.into()))
            );
            assert_eq!(journal_bytes(&fx), raw);
            assert_eq!(paths[idx].symlink_metadata().unwrap().ino(), blocked);
            assert_eq!(ino(&paths[1 - idx]), other);
        }
    }
}

#[test]
fn staging_errors_have_recovery_result_codes_without_success_fields() {
    for (error, code) in [
        (
            InstallError::StagingPending("unlink failed".into()),
            "staging_cleanup_pending",
        ),
        (
            InstallError::StagingConflict(BIN_TMP.into()),
            "staging_conflict",
        ),
    ] {
        assert_eq!(error.class(), FailureClass::RecoveryRequired);
        let rec = ResultRecord::from_result(&Err(error));
        assert_eq!(rec.code, code);
        assert_eq!(rec.status, ResultStatus::RecoveryRequired);
        assert!(
            serde_json::to_value(rec)
                .unwrap()
                .get("staging_cleanup")
                .is_none()
        );
    }
}

#[test]
fn journal_and_receipt_serialization_keep_pinned_main_wire_bytes() {
    let sha256 = ArtifactSha256::from_bytes([0; 32]);
    let body = ReceiptBody {
        schema: 1,
        identity: identity_for("1.0.0", CliTarget::LinuxX64),
        package_id: "com.kanade.cli".into(),
        artifact_sha256: sha256,
        artifact_size_bytes: 42,
        manifest_sha256: sha256,
        publisher_key_id: "publisher".into(),
        trust_set_id: "fleet".into(),
        trust_sequence: 1,
        binary_sha256: sha256,
        binary_size_bytes: 21,
        mode: 0o755,
        uid: 0,
        gid: 0,
        install_path: "/usr/local/bin/kanade".into(),
        origin: Origin::Installed,
        adopted_from: None,
        plan_id: "plan".into(),
        plan_digest: sha256,
        job_id: "job".into(),
        exec_id: "exec".into(),
        installed_at_unix: T0 as i64,
    };
    let receipt = Receipt::new(body.clone());
    let journal = JournalFile::new(JournalBody {
        schema: 1,
        txn_id: "txn".into(),
        job_id: "job".into(),
        exec_id: "exec".into(),
        kind: InstallKind::Fresh,
        phase: Phase::Committed,
        recovery_attempts: 0,
        new_receipt: body,
        prev: None,
        linux_swap: Some(LinuxSwap {
            new_binary: FileEvidence {
                id: [1, 2],
                sha256,
                size: 21,
            },
            old_receipt: None,
            new_receipt: FileEvidence {
                id: [3, 4],
                sha256,
                size: 500,
            },
        }),
        note: None,
    });
    assert_eq!(
        String::from(ArtifactSha256::of(&receipt.to_bytes())),
        "f80c600c341b7a7c70027d9df87e914039ab5b443f8cdb2b5dccfcf31aa9dad9",
    );
    assert_eq!(
        String::from(ArtifactSha256::of(&journal.to_bytes())),
        "a260c488e3a85ac2273d71cdd2f4c7926af05f40c3ee44bd16771cdf33f1a508",
    );
}

fn native_fixture(wait_for_stdin: bool) -> (CliTarget, Vec<u8>) {
    #[cfg(target_arch = "x86_64")]
    let (target, mut code) = (
        CliTarget::LinuxX64,
        vec![
            0xb8, 1, 0, 0, 0, 0xbf, 1, 0, 0, 0, 0x48, 0x8d, 0x35, 0x10, 0, 0, 0, 0xba, 13, 0, 0, 0,
            0x0f, 0x05, 0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05,
        ],
    );
    #[cfg(target_arch = "aarch64")]
    let (target, mut code) = (
        CliTarget::LinuxArm64,
        [
            0xd2800020u32,
            0x100000e1,
            0xd28001a2,
            0xd2800808,
            0xd4000001,
            0xd2800000,
            0xd2800ba8,
            0xd4000001,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>(),
    );
    // On request, read one byte (or EOF) before exiting. This keeps the
    // executable mapped across an update without timing or procfs polling.
    if wait_for_stdin {
        #[cfg(target_arch = "x86_64")]
        {
            let read = [
                0x31, 0xc0, 0x31, 0xff, 0x48, 0x89, 0xe6, 0xba, 1, 0, 0, 0, 0x0f, 0x05,
            ];
            code[13] += read.len() as u8;
            code.splice(24..24, read);
        }
        #[cfg(target_arch = "aarch64")]
        {
            code[4..8].copy_from_slice(&0x10000181u32.to_le_bytes());
            code.splice(
                20..20,
                [
                    0xd2800000u32,
                    0x910003e1,
                    0xd2800022,
                    0xd28007e8,
                    0xd4000001,
                ]
                .into_iter()
                .flat_map(u32::to_le_bytes),
            );
        }
    }
    code.extend(b"kanade 1.0.0\nVERSION=1.0.0;");
    (target, elf(target, false, &code))
}

#[test]
fn cleanup_unlinks_displaced_inode_while_old_native_cli_is_running() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let fx = Fx::new();
    let (target, old_binary) = native_fixture(true);
    let mut a = build(&fx, target, "1.0.0");
    a.payload = Some(old_binary);
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a.build()).unwrap();
    let old = ino(&fx.exe_path());
    let mut child = Command::new(fx.exe_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 13];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"kanade 1.0.0\n");
    let update = run(&fx, &inst(&fx, target), &b);
    let running = child.try_wait().unwrap().is_none();
    let write = child.stdin.take().unwrap().write_all(b"q");
    assert!(child.wait().unwrap().success());
    write.unwrap();
    assert!(running);
    let report = update.unwrap();
    assert_eq!(report.outcome, InstallOutcome::Updated);
    assert_eq!(report.staging_cleanup, None);
    assert_ne!(ino(&fx.exe_path()), old);
    assert_clean(&fx);
}

#[test]
fn native_fixed_path_probe_executes_a_static_elf_on_this_host() {
    let fx = Fx::new();
    let (target, binary) = native_fixture(false);
    let mut b = build(&fx, target, "1.0.0");
    b.payload = Some(binary);
    let installer = Installer::new_linux(fx.roots.clone()).with_clock(Box::new(Clock));
    let rep = run(&fx, &installer, &b.build()).unwrap();
    assert_eq!(
        rep.execution,
        ExecutionObservation::VersionObserved {
            line: "kanade 1.0.0".into()
        }
    );
}

// ---- the production policy, over a temporary layout ---------------------------------

mod production_policy {
    use super::super::super::production::{Layout, Step, admin, admin_made, owned};
    use super::*;

    const INSTALL: &[Step] = &[admin_made("usr-local-bin")];
    const STATE: &[Step] = &[owned("deploy")];
    const LOCK: &[Step] = &[admin("run"), admin_made("kanade")];

    fn prod(fx: &Fx, target: CliTarget) -> Installer {
        let run_dir = fx.base.join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        Installer::for_layout(
            Layout::under(fx.base.clone(), INSTALL, STATE, LOCK),
            fx.roots.clone(),
            Box::new(Shared(fx.probe.clone())),
            target,
        )
        .with_clock(Box::new(Clock))
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn installs_updates_and_leaves_an_unmanaged_executable_alone() {
        for target in TARGETS {
            let fx = Fx::new();
            let installer = prod(&fx, target);
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            assert_eq!(
                run(&fx, &installer, &a).unwrap().outcome,
                InstallOutcome::Installed
            );
            assert_eq!(mode(&fx.roots.deploy_dir), 0o700);
            assert_eq!(mode(&fx.base.join("run/kanade/deploy.lock")), 0o600);
            assert_eq!(mode(&fx.exe_path()), 0o755);
            assert_eq!(
                run(&fx, &installer, &b).unwrap().outcome,
                InstallOutcome::Updated
            );
            assert_eq!(fx.exe().unwrap(), b.binary);

            // Something else put a CLI there: it is refused, byte for byte intact.
            let other = Fx::new();
            let installer = prod(&other, target);
            let theirs = b"installed by the native script".to_vec();
            std::fs::create_dir(&other.roots.install_dir).unwrap();
            std::fs::set_permissions(
                &other.roots.install_dir,
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            std::fs::write(other.exe_path(), &theirs).unwrap();
            std::fs::set_permissions(other.exe_path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            assert!(matches!(
                run(&other, &installer, &a),
                Err(InstallError::UnmanagedExisting(_))
            ));
            assert_eq!(other.exe().unwrap(), theirs);
            assert_eq!(other.receipt_raw(), None);
            assert!(other.probe.calls().is_empty());
        }
    }

    #[test]
    fn a_directory_that_does_not_qualify_is_refused_and_not_repaired() {
        let fx = Fx::new();
        let installer = prod(&fx, TARGETS[0]);
        std::fs::create_dir(&fx.roots.install_dir).unwrap();
        std::fs::set_permissions(
            &fx.roots.install_dir,
            std::fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        let pkg = build(&fx, TARGETS[0], "1.0.0").build();
        let err = run(&fx, &installer, &pkg).unwrap_err();
        assert_eq!(err.code(), "unsafe_install_dir", "{err}");
        // The detail names the directory and why, for the Agent log.
        assert!(err.to_string().contains("mode 775"), "{err}");
        assert_eq!(mode(&fx.roots.install_dir), 0o775);
        assert_eq!(fx.exe(), None);
        assert!(fx.probe.calls().is_empty());
    }

    #[test]
    fn the_locks_are_taken_in_one_order_and_one_bound_and_the_runtime_directory_returns() {
        let target = TARGETS[0];
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        let installer = prod(&fx, target).with_lock_wait(Duration::ZERO);
        run(&fx, &installer, &a).unwrap();
        let owner = fx.roots.owner;
        let runtime = || {
            let dir = Dir::open_absolute(&fx.base.join("run/kanade"), None, owner).unwrap();
            FileLock::acquire(&dir, "deploy.lock", owner, Duration::ZERO).unwrap()
        };

        // The runtime lock is the outer one: while it is held nothing of the
        // state lock is taken.
        let held = runtime().unwrap();
        assert_eq!(run(&fx, &installer, &b), Err(InstallError::LockTimeout));
        assert_eq!(installer.recover_linux(), Err(InstallError::LockTimeout));
        drop(operator_lock(&fx));
        drop(held);

        // The legacy lock alone also blocks, and releases the runtime lock.
        let legacy = operator_lock(&fx);
        assert_eq!(run(&fx, &installer, &b), Err(InstallError::LockTimeout));
        drop(runtime().expect("a timed-out attempt keeps no lock"));
        drop(legacy);

        // The wait is bounded as a whole.
        let held = runtime().unwrap();
        let waiting = prod(&fx, target).with_lock_wait(Duration::from_millis(300));
        let started = std::time::Instant::now();
        assert_eq!(run(&fx, &waiting, &b), Err(InstallError::LockTimeout));
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(held);

        // After a reboot the runtime directory is gone and made again.
        std::fs::remove_dir_all(fx.base.join("run/kanade")).unwrap();
        run(&fx, &installer, &b).unwrap();
        assert!(fx.base.join("run/kanade/deploy.lock").exists());
    }

    #[test]
    fn every_crash_and_disk_fault_ends_with_the_whole_old_pair_or_the_whole_new_one() {
        let target = TARGETS[0];
        let phases = [
            Phase::Prepared,
            Phase::Staged,
            Phase::BackedUp,
            Phase::Swapping,
            Phase::Swapped,
            Phase::ReceiptWritten,
            Phase::Committed,
        ];
        for update in [false, true] {
            let crashes = phases
                .into_iter()
                .filter(|&p| update || p != Phase::BackedUp)
                .flat_map(|p| [Point::BeforePhase(p), Point::AfterPhase(p)])
                .chain([
                    Point::StageWrite,
                    Point::Swap,
                    Point::ReceiptWrite,
                    Point::AfterReceiptSwap,
                ])
                .map(|p| (p, Fault::Crash));
            let full_disk = [
                Point::StageWrite,
                Point::BackupWrite,
                Point::Swap,
                Point::ReceiptWrite,
            ]
            .into_iter()
            .filter(|&p| update || p != Point::BackupWrite)
            .map(|p| (p, Fault::Errno(ENOSPC)));
            for (point, fault) in crashes.chain(full_disk) {
                let fx = Fx::new();
                let a = build(&fx, target, "1.0.0").build();
                let b = build(&fx, target, "2.0.0").build();
                if update {
                    run(&fx, &prod(&fx, target), &a).unwrap();
                }
                let (old, receipt) = (fx.exe(), fx.receipt_raw());
                let faulty = prod(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                    if p == point { fault } else { Fault::Pass }
                }))));
                assert!(run(&fx, &faulty, &b).is_err(), "{point:?} {fault:?}");
                prod(&fx, target).recover_linux().unwrap();
                if (point, fault) == (Point::AfterPhase(Phase::Committed), Fault::Crash) {
                    assert_eq!(fx.exe().unwrap(), b.binary);
                    assert_eq!(
                        fx.receipt().unwrap().body.identity.version().as_str(),
                        "2.0.0"
                    );
                } else {
                    assert_eq!(fx.exe(), old, "{point:?} {fault:?}");
                    assert_eq!(fx.receipt_raw(), receipt, "{point:?} {fault:?}");
                }
                assert_eq!(prod(&fx, target).recover_linux().unwrap(), None);
            }
        }
    }

    /// The exchange works through the held staging handle, and recovery
    /// opens the path afresh. A staging directory replaced or mounted over
    /// between the two would hide the displaced executable, so it is refused
    /// before the exchange and the old pair stays.
    #[test]
    fn a_staging_directory_replaced_before_the_exchange_is_refused() {
        let target = TARGETS[0];
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &prod(&fx, target), &a).unwrap();
        let (old, receipt) = (fx.exe(), fx.receipt_raw());
        let staging = fx.roots.install_dir.join(STAGING_DIR);
        let aside = fx.base.join("staging-aside");
        let faulty = prod(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
            if p == Point::Swap {
                std::fs::rename(&staging, &aside).unwrap();
                std::fs::create_dir(&staging).unwrap();
                std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Fault::Pass
        }))));
        let err = run(&fx, &faulty, &b).unwrap_err();
        assert_eq!(err.code(), "unsafe_staging_dir", "{err}");
        assert_eq!(fx.exe(), old);
        assert_eq!(fx.receipt_raw(), receipt);
    }
}

/// The Linux half of `a_lost_journal_write_then_a_stop_after_any_later_step_ends_in_a_whole_pair`:
/// the same lost journal writes and stops, through the Linux transaction and
/// `recover_linux`.
#[test]
fn a_lost_journal_write_then_a_stop_after_any_later_step_ends_in_a_whole_linux_pair() {
    use super::{LOSABLE_JOURNAL_WRITES, journal_loss};
    let target = TARGETS[0];
    for rollback in [false, true] {
        for sticky in [false, true] {
            for phase in LOSABLE_JOURNAL_WRITES {
                for stop in 0.. {
                    let case = format!("{phase:?} sticky={sticky} rollback={rollback} stop={stop}");
                    let fx = Fx::new();
                    let a = build(&fx, target, "1.0.0").build();
                    let b = build(&fx, target, "2.0.0").build();
                    run(&fx, &inst(&fx, target), &a).unwrap();
                    let (hook, loss) = journal_loss(phase, sticky, rollback, stop);
                    let faulty = inst(&fx, target).with_faults(Box::new(Hook(Box::new(hook))));
                    let first = run(&fx, &faulty, &b);
                    let (injected, stopped) = {
                        let l = loss.lock().unwrap();
                        (l.injected, l.stopped)
                    };
                    assert!(
                        !matches!(first, Err(InstallError::RecoveryRequired(_))),
                        "{case}: {first:?}"
                    );
                    inst(&fx, target)
                        .recover_linux()
                        .unwrap_or_else(|e| panic!("{case}: restart: {e:?}"));
                    let exe = fx.exe().unwrap();
                    assert!(exe == a.binary || exe == b.binary, "{case}");
                    assert_eq!(
                        fx.receipt().unwrap().body.binary_sha256,
                        ArtifactSha256::of(&exe),
                        "{case}"
                    );
                    assert_eq!(inst(&fx, target).recover_linux().unwrap(), None, "{case}");
                    if !injected || !stopped {
                        break;
                    }
                }
            }
        }
    }
}
