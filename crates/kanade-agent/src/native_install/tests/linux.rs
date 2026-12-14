use super::*;
use std::os::fd::AsRawFd;

const TARGETS: [CliTarget; 2] = [CliTarget::LinuxX64, CliTarget::LinuxArm64];
const CODE: u64 = 176;
const ADDR: u64 = 0x400000;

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
        let staged = fx.roots.install_dir.join(STAGING_DIR).join("kanade.new");
        let replacement = staged.with_extension("foreign");
        std::fs::copy(&staged, &replacement).unwrap();
        let id = ino(&replacement);
        assert_ne!(id, ino(&staged));
        std::fs::rename(&replacement, &staged).unwrap();
        assert!(matches!(
            run(&fx, &installer, &b),
            Err(InstallError::RecoveryRequired(_))
        ));
        assert_eq!(fx.journal().unwrap().phase, Phase::Committed);
        assert_eq!(ino(&staged), id);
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
                    Point::StageReceipt,
                    Point::AfterStageReceiptPublish,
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
                installer.recover_linux().unwrap();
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
                assert!(fx.staging_entries().is_empty(), "{point:?}");
                assert!(
                    !fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists(),
                    "{point:?}"
                );
                assert_eq!(installer.recover_linux().unwrap(), None, "{point:?}");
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
            assert!(fx.staging_entries().is_empty(), "{checkpoint:?}");
            assert!(
                !fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists(),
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
                    // The shadow already holds the previous record; swap it for a directory.
                    let _ = std::fs::remove_file(&tmp);
                    std::fs::create_dir(&tmp).unwrap();
                    if after_receipt {
                        return Fault::Errno(ENOSPC);
                    }
                }
                Fault::Pass
            }))));
            assert!(matches!(
                run(&fx, &failing, &b),
                Err(InstallError::RecoveryRequired(_))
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
            std::fs::copy(&path, &replacement).unwrap();
            assert_ne!(ino(&path), ino(&replacement));
            let id = ino(&replacement);
            std::fs::rename(&replacement, &path).unwrap();
            let before = fx.snapshot();
            assert!(matches!(
                installer.recover_linux(),
                Err(InstallError::RecoveryRequired(_))
            ));
            assert_eq!(ino(&path), id);
            assert_eq!(fx.snapshot(), before);
            assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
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
fn native_fixed_path_probe_executes_a_static_elf_on_this_host() {
    let fx = Fx::new();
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
    // Tiny write/exit program, generated for the test host; not a release binary.
    code.extend(b"kanade 1.0.0\n");
    let mut b = build(&fx, target, "1.0.0");
    b.payload = Some(elf(target, false, &code));
    let installer = Installer::new_linux(fx.roots.clone()).with_clock(Box::new(Clock));
    let rep = run(&fx, &installer, &b.build()).unwrap();
    assert_eq!(
        rep.execution,
        ExecutionObservation::VersionObserved {
            line: "kanade 1.0.0".into()
        }
    );
}

#[derive(Debug, PartialEq, Eq)]
struct LivePair {
    exe: Option<(u64, Vec<u8>)>,
    receipt: Option<(u64, Vec<u8>)>,
}

fn live_pair(fx: &Fx) -> LivePair {
    let exe = fx.exe().map(|bytes| (ino(&fx.exe_path()), bytes));
    let receipt_path = fx.roots.deploy_dir.join(RECEIPT_NAME);
    let receipt = fx.receipt_raw().map(|bytes| (ino(&receipt_path), bytes));
    LivePair { exe, receipt }
}

fn interrupt_at_terminal(fx: &Fx, target: CliTarget, phase: Phase) -> (Pkg, Pkg) {
    let a = build(fx, target, "1.0.0").build();
    let b = build(fx, target, "2.0.0").build();
    run(fx, &inst(fx, target), &a).unwrap();
    let interrupted =
        inst(fx, target).with_faults(Box::new(Hook(Box::new(move |p| match phase {
            Phase::Committed if p == Point::AfterPhase(Phase::Committed) => Fault::Crash,
            Phase::RolledBack if p == Point::AfterReceiptSwap => Fault::Errno(ENOSPC),
            Phase::RolledBack if p == Point::AfterPhase(Phase::RolledBack) => Fault::Crash,
            Phase::Abandoned if p == Point::BackupWrite => Fault::Errno(ENOSPC),
            Phase::Abandoned if p == Point::AfterPhase(Phase::Abandoned) => Fault::Crash,
            _ => Fault::Pass,
        }))));
    assert_eq!(run(fx, &interrupted, &b), Err(InstallError::Interrupted));
    assert_eq!(fx.journal().unwrap().phase, phase);
    assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
    assert!(fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists());
    (a, b)
}

#[test]
fn standalone_recovery_cleans_terminal_staging_after_interruption() {
    for target in TARGETS {
        for phase in [Phase::Committed, Phase::RolledBack, Phase::Abandoned] {
            let fx = Fx::new();
            let (_a, _b) = interrupt_at_terminal(&fx, target, phase);
            let live_before = live_pair(&fx);
            let probes = fx.probe.calls();
            // Standalone recovery does not require active trust or re-approval.
            fx.trust(&[], &[&fx.publisher], 2);

            let fresh = inst(&fx, target);
            assert_eq!(fresh.recover_linux().unwrap(), None, "{phase:?}");
            assert_eq!(fx.journal().unwrap().phase, phase, "{phase:?}");
            assert!(fx.staging_entries().is_empty(), "{phase:?}");
            assert!(
                !fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists(),
                "{phase:?}"
            );
            assert_eq!(live_pair(&fx), live_before, "{phase:?}");
            assert_eq!(fx.probe.calls(), probes, "{phase:?}");
            // Repeated standalone recovery is idempotent.
            assert_eq!(fresh.recover_linux().unwrap(), None, "{phase:?}");
            assert_eq!(live_pair(&fx), live_before, "{phase:?}");
            assert_eq!(fx.probe.calls(), probes, "{phase:?}");
        }
    }
}

#[test]
fn standalone_recovery_retains_substituted_terminal_staging_without_mutating_live_pair() {
    for target in TARGETS {
        for phase in [Phase::Committed, Phase::RolledBack, Phase::Abandoned] {
            for substitute_receipt in [false, true] {
                let fx = Fx::new();
                let (_a, _b) = interrupt_at_terminal(&fx, target, phase);
                let staged_bin = fx.roots.install_dir.join(STAGING_DIR).join("kanade.new");
                let staged_rcpt = fx.roots.deploy_dir.join("cli.receipt.json.tmp");
                let (path, mode) = if substitute_receipt {
                    (&staged_rcpt, 0o600)
                } else {
                    (&staged_bin, INSTALL_MODE)
                };
                let replacement = path.with_extension("foreign");
                std::fs::copy(path, &replacement).unwrap();
                std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(mode))
                    .unwrap();
                let foreign_ino = ino(&replacement);
                assert_ne!(foreign_ino, ino(path));
                std::fs::rename(&replacement, path).unwrap();

                let other = if substitute_receipt {
                    &staged_bin
                } else {
                    &staged_rcpt
                };
                let other_ino = ino(other);
                let journal = fx.roots.deploy_dir.join(JOURNAL_NAME);
                let journal_before = (ino(&journal), std::fs::read(&journal).unwrap());
                let foreign_tmp = fx.roots.deploy_dir.join("cli.journal.json.tmp");
                std::fs::write(&foreign_tmp, b"unrelated journal temporary file").unwrap();
                let foreign_tmp_ino = ino(&foreign_tmp);
                let live_before = live_pair(&fx);
                let snapshot_before = fx.snapshot();
                let probes = fx.probe.calls();

                let fresh = inst(&fx, target);
                for _ in 0..2 {
                    assert!(
                        matches!(
                            fresh.recover_linux(),
                            Err(InstallError::RecoveryRequired(_))
                        ),
                        "{phase:?} substitute_receipt={substitute_receipt}"
                    );
                    assert_eq!(
                        (ino(&journal), std::fs::read(&journal).unwrap()),
                        journal_before
                    );
                    assert_eq!(ino(&foreign_tmp), foreign_tmp_ino);
                    assert_eq!(ino(path), foreign_ino);
                    assert_eq!(ino(other), other_ino);
                    assert_eq!(live_pair(&fx), live_before);
                    assert_eq!(fx.snapshot(), snapshot_before);
                    assert_eq!(fx.probe.calls(), probes);
                }
            }
        }
    }
}

#[test]
fn terminal_cleanup_keeps_replacement_raced_into_stage() {
    let fx = Fx::new();
    let target = CliTarget::LinuxX64;
    interrupt_at_terminal(&fx, target, Phase::Committed);
    let txn = fx.journal().unwrap().txn_id;
    let live_before = live_pair(&fx);
    let staged = fx.roots.deploy_dir.join("cli.receipt.json.tmp");
    let replacement = staged.with_extension("foreign");
    let bytes = std::fs::read(&staged).unwrap();
    std::fs::copy(&staged, &replacement).unwrap();
    let foreign_ino = ino(&replacement);
    let stage_hook = staged.clone();
    let installer = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
        if p == Point::BeforeStageCapture && replacement.exists() {
            std::fs::rename(&replacement, &stage_hook).unwrap();
        }
        Fault::Pass
    }))));
    assert!(matches!(
        installer.recover_linux(),
        Err(InstallError::RecoveryRequired(_))
    ));
    // The substitute was moved, not deleted, and kept whole.
    let kept = fx
        .roots
        .deploy_dir
        .join(QUARANTINE_DIR)
        .join(format!("cli.receipt.json.tmp.{txn}"));
    assert_eq!(ino(&kept), foreign_ino);
    assert_eq!(std::fs::read(&kept).unwrap(), bytes);
    assert!(!staged.exists());
    assert_eq!(fx.journal().unwrap().phase, Phase::Committed);
    assert_eq!(live_pair(&fx), live_before);

    // Restart: the kept entry is left alone and cleanup completes.
    assert_eq!(inst(&fx, target).recover_linux().unwrap(), None);
    assert_eq!(ino(&kept), foreign_ino);
    assert_eq!(std::fs::read(&kept).unwrap(), bytes);
    assert!(fx.staging_entries().is_empty());
    assert_eq!(live_pair(&fx), live_before);
}

#[test]
fn published_receipt_failure_and_failed_unlink_are_retryable() {
    for cleanup_fault in [Fault::Errno(libc::EIO), Fault::Crash] {
        let fx = Fx::new();
        let target = CliTarget::LinuxX64;
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);
        let probes = fx.probe.calls();
        let failing = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| match p {
            Point::AfterStageReceiptPublish => Fault::Errno(ENOSPC),
            Point::BeforeQuarantineNeutralize => cleanup_fault,
            _ => Fault::Pass,
        }))));
        let err = run(&fx, &failing, &b).unwrap_err();
        if cleanup_fault == Fault::Crash {
            assert_eq!(err, InstallError::Interrupted);
        } else {
            assert!(matches!(err, InstallError::RecoveryRequired(_)));
        }
        let journal = fx.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned);
        let evidence = journal.linux_staged.unwrap().new_receipt.unwrap();
        let captured = fx
            .roots
            .deploy_dir
            .join(QUARANTINE_DIR)
            .join(format!("cli.receipt.json.tmp.{}", journal.txn_id));
        assert_eq!(ino(&captured), evidence.id[1]);
        assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
        assert_eq!(live_pair(&fx), live_before);

        let fresh = inst(&fx, target);
        assert_eq!(fresh.recover_linux().unwrap(), None);
        // Emptied in place, never unlinked.
        assert_eq!(std::fs::metadata(&captured).unwrap().len(), 0);
        assert!(fx.staging_entries().is_empty());
        assert_eq!(live_pair(&fx), live_before);
        assert_eq!(fx.probe.calls(), probes);
        assert_eq!(
            run(&fx, &fresh, &b).unwrap().outcome,
            InstallOutcome::Updated
        );
        assert_eq!(fx.exe().unwrap(), b.binary);
        assert_eq!(
            fx.receipt().unwrap().body.identity.version().as_str(),
            "2.0.0"
        );
    }
}

#[test]
fn receipt_staging_failure_recovers_and_allows_retry_from_fresh_installer() {
    for target in TARGETS {
        for update in [false, true] {
            for (journal_blocked, abandon_fails) in [(false, false), (true, false), (false, true)] {
                let fx = Fx::new();
                let a = build(&fx, target, "1.0.0").build();
                let b = build(&fx, target, "2.0.0").build();
                if update {
                    run(&fx, &inst(&fx, target), &a).unwrap();
                }
                let live_before = live_pair(&fx);
                let blocker = fx.roots.deploy_dir.join("cli.journal.json.tmp");
                let tmp = blocker.clone();
                let failing = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                    if p == Point::StageReceipt {
                        if journal_blocked {
                            // The shadow already holds the previous record; swap it for a directory.
                            let _ = std::fs::remove_file(&tmp);
                            std::fs::create_dir(&tmp).unwrap();
                        }
                        return Fault::Errno(ENOSPC);
                    }
                    if abandon_fails && p == Point::BeforePhase(Phase::Abandoned) {
                        return Fault::Errno(ENOSPC);
                    }
                    Fault::Pass
                }))));

                let err = run(&fx, &failing, &b).unwrap_err();
                assert_eq!(
                    live_pair(&fx),
                    live_before,
                    "live pair must stay unchanged on failure"
                );
                assert!(
                    !fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists(),
                    "failed staged receipt should be cleaned safely"
                );

                if journal_blocked || abandon_fails {
                    assert!(matches!(err, InstallError::RecoveryRequired(_)), "{err}");
                    let journal = fx.journal().unwrap();
                    assert_eq!(journal.phase, Phase::Prepared);
                    assert!(journal.linux_staged.is_some());
                    assert!(journal.linux_swap.is_none());
                    assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
                    if journal_blocked {
                        std::fs::remove_dir(&blocker).unwrap();
                    }

                    let probes = fx.probe.calls();
                    let fresh = inst(&fx, target);
                    assert!(
                        fresh.recover_linux().unwrap().is_some(),
                        "fresh installer should recover persisted Prepared state"
                    );
                    assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
                    assert!(fx.staging_entries().is_empty());
                    assert!(!fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists());
                    assert_eq!(live_pair(&fx), live_before);
                    assert_eq!(fx.probe.calls(), probes);
                    assert_eq!(fresh.recover_linux().unwrap(), None);
                } else {
                    assert_eq!(err.class(), FailureClass::Rejected, "{err}");
                    assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
                    assert!(fx.staging_entries().is_empty());
                    assert!(!fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists());

                    let probes = fx.probe.calls();
                    let fresh = inst(&fx, target);
                    assert_eq!(fresh.recover_linux().unwrap(), None);
                    assert_eq!(live_pair(&fx), live_before);
                    assert_eq!(fx.probe.calls(), probes);
                }

                // Retry from a fresh installer instance succeeds and updates the live pair.
                let retry = inst(&fx, target);
                let rep = run(&fx, &retry, &b).unwrap();
                assert_eq!(
                    rep.outcome,
                    if update {
                        InstallOutcome::Updated
                    } else {
                        InstallOutcome::Installed
                    }
                );
                assert_eq!(fx.exe().unwrap(), b.binary);
                assert_eq!(
                    fx.receipt().unwrap().body.identity.version().as_str(),
                    "2.0.0"
                );
                if update {
                    assert_ne!(live_pair(&fx).exe.unwrap().0, live_before.exe.unwrap().0);
                    assert_ne!(
                        live_pair(&fx).receipt.unwrap().0,
                        live_before.receipt.unwrap().0
                    );
                }
                assert!(fx.staging_entries().is_empty());
                assert!(!fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists());
            }
        }
    }
}

#[test]
fn receipt_staging_failure_retains_substituted_or_unproved_files() {
    for target in TARGETS {
        for case in ["sub_receipt", "sub_binary", "crash_receipt"] {
            let fx = Fx::new();
            let a = build(&fx, target, "1.0.0").build();
            let b = build(&fx, target, "2.0.0").build();
            run(&fx, &inst(&fx, target), &a).unwrap();
            let live_before = live_pair(&fx);

            let staged_bin = fx.roots.install_dir.join(STAGING_DIR).join("kanade.new");
            let staged_rcpt = fx.roots.deploy_dir.join("cli.receipt.json.tmp");
            let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
            let staged_bin_hook = staged_bin.clone();
            let staged_rcpt_hook = staged_rcpt.clone();
            let foreign_ino = Arc::new(Mutex::new(None::<u64>));
            let foreign_ino_hook = foreign_ino.clone();
            let new_bin_bytes = b.binary.clone();

            let fault = inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                if p == Point::StageReceipt {
                    match case {
                        "sub_receipt" => {
                            let body = JournalFile::parse(&std::fs::read(&journal_path).unwrap())
                                .unwrap()
                                .body
                                .new_receipt;
                            let exact_receipt_bytes = Receipt::new(body).to_bytes();
                            let replacement = staged_rcpt_hook.with_extension("foreign");
                            std::fs::write(&replacement, &exact_receipt_bytes).unwrap();
                            std::fs::set_permissions(
                                &replacement,
                                std::fs::Permissions::from_mode(0o600),
                            )
                            .unwrap();
                            *foreign_ino_hook.lock().unwrap() = Some(ino(&replacement));
                            std::fs::rename(&replacement, &staged_rcpt_hook).unwrap();
                            return Fault::Errno(ENOSPC);
                        }
                        "sub_binary" => {
                            let replacement = staged_bin_hook.with_extension("foreign");
                            std::fs::write(&replacement, &new_bin_bytes).unwrap();
                            std::fs::set_permissions(
                                &replacement,
                                std::fs::Permissions::from_mode(INSTALL_MODE),
                            )
                            .unwrap();
                            *foreign_ino_hook.lock().unwrap() = Some(ino(&replacement));
                            std::fs::rename(&replacement, &staged_bin_hook).unwrap();
                            return Fault::Errno(ENOSPC);
                        }
                        "crash_receipt" => return Fault::Crash,
                        _ => unreachable!(),
                    }
                }
                Fault::Pass
            }))));

            let res = run(&fx, &fault, &b);
            let probes = fx.probe.calls();
            if case == "crash_receipt" {
                assert_eq!(res, Err(InstallError::Interrupted));
                assert!(staged_bin.exists());
                assert!(!staged_rcpt.exists());
                assert!(inst(&fx, target).recover_linux().unwrap().is_some());
                assert!(fx.staging_entries().is_empty());
                assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
            } else {
                assert!(
                    matches!(res, Err(InstallError::RecoveryRequired(_))),
                    "{case}: {res:?}"
                );
                assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
                let expected_ino = foreign_ino.lock().unwrap().unwrap();
                if case == "sub_receipt" {
                    assert_eq!(ino(&staged_rcpt), expected_ino);
                    assert!(staged_bin.exists());
                } else {
                    assert_eq!(ino(&staged_bin), expected_ino);
                    assert!(!staged_rcpt.exists());
                }
            }
            assert_eq!(live_pair(&fx), live_before, "{case}");
            assert_eq!(fx.probe.calls(), probes, "{case}");
        }
    }
}

#[test]
fn receipt_verified_before_stage_failure_cleans_both_slots_on_abandon() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);

        let failing = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| {
            if p == Point::BeforePhase(Phase::Staged) {
                Fault::Errno(ENOSPC)
            } else {
                Fault::Pass
            }
        }))));
        let err = run(&fx, &failing, &b).unwrap_err();
        assert_eq!(err.class(), FailureClass::Rejected, "{err}");
        assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned);
        assert!(fx.staging_entries().is_empty());
        assert!(!fx.roots.deploy_dir.join("cli.receipt.json.tmp").exists());
        assert_eq!(live_pair(&fx), live_before);

        let rep = run(&fx, &inst(&fx, target), &b).unwrap();
        assert_eq!(rep.outcome, InstallOutcome::Updated);

        // Also cover failure after new_receipt is verified via linux_staged
        // (before linux_swap is constructed), e.g. concurrent live receipt edit.
        let fx2 = Fx::new();
        let a2 = build(&fx2, target, "1.0.0").build();
        let b2 = build(&fx2, target, "2.0.0").build();
        run(&fx2, &inst(&fx2, target), &a2).unwrap();
        let receipt_path = fx2.roots.deploy_dir.join(RECEIPT_NAME);
        let receipt_path_hook = receipt_path.clone();
        let mutated = inst(&fx2, target).with_faults(Box::new(Hook(Box::new(move |p| {
            if p == Point::StageReceipt {
                let mut body = Receipt::parse(&std::fs::read(&receipt_path_hook).unwrap())
                    .unwrap()
                    .body;
                body.exec_id = "concurrent-edit".into();
                let updated = Receipt::new(body).to_bytes();
                let tmp = receipt_path_hook.with_extension("concurrent");
                std::fs::write(&tmp, &updated).unwrap();
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).unwrap();
                std::fs::rename(&tmp, &receipt_path_hook).unwrap();
            }
            Fault::Pass
        }))));
        let err = run(&fx2, &mutated, &b2).unwrap_err();
        assert!(matches!(err, InstallError::Concurrent(_)), "{err}");
        let journal = fx2.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned);
        assert!(journal.linux_swap.is_none());
        // Cleanup finished, so the cleanup-only evidence was dropped and the
        // abandoned journal stays readable by the previous installer.
        assert!(journal.linux_staged.is_none());
        assert!(fx2.staging_entries().is_empty());
        assert!(!fx2.roots.deploy_dir.join("cli.receipt.json.tmp").exists());
    }
}

fn receipt_tmp(fx: &Fx) -> PathBuf {
    fx.roots.deploy_dir.join("cli.receipt.json.tmp")
}

fn receipt_part(fx: &Fx, txn: &str) -> PathBuf {
    fx.roots
        .deploy_dir
        .join(format!("cli.receipt.json.tmp.part-{txn}"))
}

fn forced_named(extra: impl Fn(Point) -> Fault + Send + Sync + 'static) -> Hook {
    Hook(Box::new(move |p| match p {
        Point::ForceNamedReceipt => Fault::Errno(libc::EOPNOTSUPP),
        p => extra(p),
    }))
}

#[test]
fn forced_named_receipt_fallback_isolates_failed_attempts_and_allows_retry() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);

        // A partial named write.
        let failing = inst(&fx, target).with_faults(Box::new(forced_named(|p| match p {
            Point::NamedReceiptWrite => Fault::Errno(libc::EIO),
            _ => Fault::Pass,
        })));
        assert!(run(&fx, &failing, &b).is_err());
        let journal = fx.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned);
        let residue = receipt_part(&fx, &journal.txn_id);
        let residue_bytes = std::fs::read(&residue).unwrap();
        let residue_ino = ino(&residue);
        assert!(!residue_bytes.is_empty());
        // The shared slot was never occupied, nothing unproved was journaled,
        // and the owned executable stage is gone.
        assert!(!receipt_tmp(&fx).exists());
        assert!(journal.linux_staged.is_none());
        assert!(fx.staging_entries().is_empty());
        assert_eq!(live_pair(&fx), live_before);

        // Restart from a fresh installer: the unproved residue is preserved
        // and does not block recovery.
        let probes = fx.probe.calls();
        let fresh = inst(&fx, target);
        assert_eq!(fresh.recover_linux().unwrap(), None);
        assert_eq!(ino(&residue), residue_ino);
        assert_eq!(std::fs::read(&residue).unwrap(), residue_bytes);
        assert_eq!(live_pair(&fx), live_before);
        assert_eq!(fx.probe.calls(), probes);

        // Retry on the same forced path succeeds and updates the live pair.
        let retry = inst(&fx, target).with_faults(Box::new(forced_named(|_| Fault::Pass)));
        assert_eq!(
            run(&fx, &retry, &b).unwrap().outcome,
            InstallOutcome::Updated
        );
        assert_eq!(fx.exe().unwrap(), b.binary);
        assert_eq!(
            fx.receipt().unwrap().body.identity.version().as_str(),
            "2.0.0"
        );
        assert_ne!(live_pair(&fx), live_before);
        assert_eq!(ino(&residue), residue_ino);
        assert_eq!(std::fs::read(&residue).unwrap(), residue_bytes);
        assert!(fx.staging_entries().is_empty());
        assert!(!receipt_tmp(&fx).exists());
    }
}

#[test]
fn named_receipt_publication_conflict_keeps_foreign_file_and_cleans_owned_part_later() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);

        let foreign = receipt_tmp(&fx);
        let foreign_hook = foreign.clone();
        let failing = inst(&fx, target).with_faults(Box::new(forced_named(move |p| {
            if p == Point::StageReceipt {
                // Appears after the orphan check, before the receipt is published.
                std::fs::write(&foreign_hook, b"someone else's staging file").unwrap();
                std::fs::set_permissions(&foreign_hook, std::fs::Permissions::from_mode(0o600))
                    .unwrap();
            }
            Fault::Pass
        })));
        let err = run(&fx, &failing, &b).unwrap_err();
        assert!(matches!(err, InstallError::RecoveryRequired(_)), "{err}");
        let journal = fx.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned);
        let part = receipt_part(&fx, &journal.txn_id);
        // The owned, verified part is journaled and retained; nothing else
        // moved while the shared slot is held by an unproved file.
        assert!(journal.linux_staged.unwrap().new_receipt.is_some());
        assert!(part.exists());
        assert_eq!(
            std::fs::read(&foreign).unwrap(),
            b"someone else's staging file"
        );
        assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
        assert_eq!(live_pair(&fx), live_before);

        let fresh = inst(&fx, target);
        assert!(matches!(
            fresh.recover_linux(),
            Err(InstallError::RecoveryRequired(_))
        ));
        assert_eq!(
            std::fs::read(&foreign).unwrap(),
            b"someone else's staging file"
        );

        // Once the operator clears the foreign file, recovery finishes.
        std::fs::remove_file(&foreign).unwrap();
        assert_eq!(fresh.recover_linux().unwrap(), None);
        assert!(!part.exists());
        assert!(fx.staging_entries().is_empty());
        assert!(fx.journal().unwrap().linux_staged.is_none());
        assert_eq!(live_pair(&fx), live_before);
        assert_eq!(
            run(&fx, &fresh, &b).unwrap().outcome,
            InstallOutcome::Updated
        );
    }
}

#[test]
fn substitution_at_the_deletion_boundary_cannot_reach_a_foreign_file() {
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    interrupt_at_terminal(&fx, target, Phase::Committed);
    let txn = fx.journal().unwrap().txn_id;
    let live_before = live_pair(&fx);
    let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let journal_before = std::fs::read(&journal_path).unwrap();
    let captured = fx
        .roots
        .deploy_dir
        .join(QUARANTINE_DIR)
        .join(format!("cli.receipt.json.tmp.{txn}"));
    let foreign_bytes = b"foreign content that must survive".to_vec();
    let foreign_ino = Arc::new(Mutex::new(0u64));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook = {
        let (captured, foreign_ino, foreign_bytes) =
            (captured.clone(), foreign_ino.clone(), foreign_bytes.clone());
        Hook(Box::new(move |p| {
            if p == Point::BeforeQuarantineNeutralize
                && !done.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                // The entry was just verified; swap a foreign file in under its name.
                let replacement = captured.with_extension("foreign");
                std::fs::write(&replacement, &foreign_bytes).unwrap();
                std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o600))
                    .unwrap();
                *foreign_ino.lock().unwrap() = ino(&replacement);
                std::fs::rename(&replacement, &captured).unwrap();
            }
            Fault::Pass
        }))
    };
    let installer = inst(&fx, target).with_faults(Box::new(hook));
    assert_eq!(installer.recover_linux().unwrap(), None);
    let foreign_ino = *foreign_ino.lock().unwrap();
    assert_ne!(foreign_ino, 0);
    // Emptying goes through the verified descriptor, not the name.
    assert_eq!(ino(&captured), foreign_ino);
    assert_eq!(std::fs::read(&captured).unwrap(), foreign_bytes);
    assert_eq!(std::fs::read(&journal_path).unwrap(), journal_before);
    assert_eq!(live_pair(&fx), live_before);
    assert!(fx.staging_entries().is_empty());

    // Restart changes nothing.
    assert_eq!(inst(&fx, target).recover_linux().unwrap(), None);
    assert_eq!(ino(&captured), foreign_ino);
    assert_eq!(std::fs::read(&captured).unwrap(), foreign_bytes);
    assert_eq!(live_pair(&fx), live_before);
}

#[test]
fn terminal_cleanup_does_not_need_the_backup_directory_but_rollback_does() {
    for phase in [Phase::Committed, Phase::RolledBack, Phase::Abandoned] {
        for unusable in ["missing", "regular_file"] {
            let fx = Fx::new();
            let target = CliTarget::LinuxX64;
            interrupt_at_terminal(&fx, target, phase);
            let live_before = live_pair(&fx);
            let backup = fx.roots.deploy_dir.join(BACKUP_DIR);
            std::fs::remove_dir_all(&backup).unwrap();
            if unusable == "regular_file" {
                std::fs::write(&backup, b"not a directory").unwrap();
            }
            assert_eq!(
                inst(&fx, target).recover_linux().unwrap(),
                None,
                "{phase:?} {unusable}"
            );
            assert!(fx.staging_entries().is_empty(), "{phase:?}");
            assert!(!receipt_tmp(&fx).exists(), "{phase:?}");
            assert_eq!(fx.journal().unwrap().phase, phase);
            assert_eq!(live_pair(&fx), live_before, "{phase:?}");
        }
    }

    // A transaction that may still have to restore the old pair keeps the
    // backup prerequisite.
    let fx = Fx::new();
    let target = CliTarget::LinuxX64;
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let interrupted = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| {
        if p == Point::AfterPhase(Phase::BackedUp) {
            Fault::Crash
        } else {
            Fault::Pass
        }
    }))));
    assert_eq!(run(&fx, &interrupted, &b), Err(InstallError::Interrupted));
    let live_before = live_pair(&fx);
    std::fs::remove_dir_all(fx.roots.deploy_dir.join(BACKUP_DIR)).unwrap();
    let snapshot = fx.snapshot();
    assert!(matches!(
        inst(&fx, target).recover_linux(),
        Err(InstallError::RecoveryRequired(_))
    ));
    assert_eq!(fx.snapshot(), snapshot);
    assert_eq!(live_pair(&fx), live_before);
}

#[test]
fn cleanup_only_journal_evidence_is_dropped_by_a_validated_successor_record() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let target = CliTarget::LinuxX64;
    for case in [
        "fault",
        "crash",
        "partial_write",
        "substituted_shadow",
        "foreign_shadow",
    ] {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);
        let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
        let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let armed = Arc::new(AtomicBool::new(false));
        let foreign = b"foreign bytes that are not a journal record".to_vec();
        let failing = {
            let (shadow, foreign, armed) = (shadow.clone(), foreign.clone(), armed.clone());
            inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                let swap_shadow = || {
                    let other = shadow.with_extension("other");
                    std::fs::write(&other, &foreign).unwrap();
                    std::fs::rename(&other, &shadow).unwrap();
                };
                match p {
                    Point::StageReceipt => return Fault::Errno(ENOSPC),
                    Point::ClearCleanupEvidence => {
                        armed.store(true, Ordering::SeqCst);
                        match case {
                            "fault" => return Fault::Errno(libc::EIO),
                            "foreign_shadow" => swap_shadow(),
                            _ => {}
                        }
                    }
                    Point::JournalWrite
                        if armed.load(Ordering::SeqCst) && case == "partial_write" =>
                    {
                        return Fault::Errno(libc::EIO);
                    }
                    Point::BeforeJournalPublish if armed.load(Ordering::SeqCst) => match case {
                        "crash" => return Fault::Crash,
                        "substituted_shadow" => swap_shadow(),
                        _ => {}
                    },
                    _ => {}
                }
                Fault::Pass
            }))))
        };
        let res = run(&fx, &failing, &b);
        assert!(res.is_err(), "{case}");
        assert_eq!(fx.staging_entries().len(), 0, "{case}");
        assert_eq!(live_pair(&fx), live_before, "{case}");
        let journal = fx.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned, "{case}");
        let cleared_at_once = case == "foreign_shadow";
        // A failed, interrupted or substituted publication leaves the previous
        // record in force and still readable.
        assert_eq!(journal.linux_staged.is_none(), cleared_at_once, "{case}");
        let authoritative = std::fs::read(&journal_path).unwrap();
        if case == "substituted_shadow" {
            // The substitute is kept where it was put.
            assert_eq!(std::fs::read(&shadow).unwrap(), foreign);
        }
        if case == "foreign_shadow" {
            // An unknown shadow is kept whole in quarantine, not overwritten.
            let kept: Vec<_> = fx
                .deploy_quarantine()
                .into_iter()
                .filter(|n| n.starts_with("cli.journal.json.tmp."))
                .collect();
            assert_eq!(kept.len(), 1);
            assert_eq!(
                std::fs::read(fx.roots.deploy_dir.join(QUARANTINE_DIR).join(&kept[0])).unwrap(),
                foreign
            );
        }

        // Restart from a fresh installer: any evidence still present goes now.
        let fresh = inst(&fx, target);
        assert_eq!(fresh.recover_linux().unwrap(), None, "{case}");
        let raw = std::fs::read(&journal_path).unwrap();
        assert!(
            !String::from_utf8(raw.clone())
                .unwrap()
                .contains("linux_staged"),
            "{case}"
        );
        assert_eq!(fx.journal().unwrap().phase, Phase::Abandoned, "{case}");
        if cleared_at_once {
            assert_eq!(raw, authoritative, "{case}");
        }
        assert_eq!(live_pair(&fx), live_before, "{case}");
        assert_eq!(fresh.recover_linux().unwrap(), None, "{case}");
        assert_eq!(
            run(&fx, &fresh, &b).unwrap().outcome,
            InstallOutcome::Updated,
            "{case}"
        );
    }
}

#[test]
fn a_full_quarantine_fails_closed_and_recovery_resumes_once_an_operator_frees_it() {
    for (in_deploy, label) in [(true, "deploy"), (false, "staging")] {
        let fx = Fx::new();
        let target = CliTarget::LinuxX64;
        interrupt_at_terminal(&fx, target, Phase::Committed);
        let live_before = live_pair(&fx);
        let quarantine = if in_deploy {
            fx.roots.deploy_dir.join(QUARANTINE_DIR)
        } else {
            fx.roots.install_dir.join(STAGING_DIR).join(QUARANTINE_DIR)
        };
        std::fs::create_dir(&quarantine).unwrap();
        std::fs::set_permissions(&quarantine, std::fs::Permissions::from_mode(0o700)).unwrap();
        for n in 0..512 {
            std::fs::write(quarantine.join(format!("kept-{n}")), format!("entry {n}")).unwrap();
        }
        let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let journal_before = std::fs::read(&journal_path).unwrap();
        let err = inst(&fx, target).recover_linux().unwrap_err();
        assert!(
            matches!(&err, InstallError::RecoveryRequired(m) if m.contains("full")),
            "{label}: {err}"
        );
        assert_eq!(
            std::fs::read_dir(&quarantine).unwrap().count(),
            512,
            "{label}"
        );
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_before);
        assert_eq!(live_pair(&fx), live_before, "{label}");
        // What the full quarantine could not take stays where it was.
        if in_deploy {
            assert!(receipt_tmp(&fx).exists());
        } else {
            assert_eq!(fx.staging_entries(), vec!["kanade.new"]);
        }
        // Existing kept entries are untouched.
        assert_eq!(
            std::fs::read(quarantine.join("kept-7")).unwrap(),
            b"entry 7"
        );

        std::fs::remove_file(quarantine.join("kept-0")).unwrap();
        std::fs::remove_file(quarantine.join("kept-1")).unwrap();
        assert_eq!(inst(&fx, target).recover_linux().unwrap(), None, "{label}");
        assert!(fx.staging_entries().is_empty(), "{label}");
        assert!(!receipt_tmp(&fx).exists(), "{label}");
        assert_eq!(live_pair(&fx), live_before, "{label}");
    }
}

#[test]
fn unpublishable_unnamed_receipt_does_not_leave_stale_evidence_that_blocks_the_named_fallback() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);

        // The unnamed receipt cannot be named, and the named fallback then
        // fails part-way and cannot clean up after itself.
        let failing = inst(&fx, target).with_faults(Box::new(Hook(Box::new(|p| match p {
            Point::PublishUnnamedReceipt => Fault::Errno(libc::ENOENT),
            Point::NamedReceiptWrite => Fault::Errno(libc::EIO),
            _ => Fault::Pass,
        }))));
        assert!(run(&fx, &failing, &b).is_err());
        let journal = fx.journal().unwrap();
        assert_eq!(journal.phase, Phase::Abandoned);
        let residue = receipt_part(&fx, &journal.txn_id);
        let residue_ino = ino(&residue);
        // Cleanup completed despite the residue: the dead unnamed inode's
        // evidence was dropped before the named attempt started.
        assert!(journal.linux_staged.is_none());
        assert!(fx.staging_entries().is_empty());
        assert!(!receipt_tmp(&fx).exists());
        assert_eq!(live_pair(&fx), live_before);

        let fresh = inst(&fx, target);
        assert_eq!(fresh.recover_linux().unwrap(), None);
        assert_eq!(ino(&residue), residue_ino);
        assert_eq!(
            run(&fx, &fresh, &b).unwrap().outcome,
            InstallOutcome::Updated
        );
        assert_eq!(ino(&residue), residue_ino);
    }
}

fn fill_quarantine(dir: &Path, count: usize) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    for n in 0..count {
        std::fs::write(dir.join(format!("kept-{n}")), format!("entry {n}")).unwrap();
    }
}

#[test]
fn a_nearly_full_quarantine_refuses_an_update_before_anything_changes() {
    for in_deploy in [false, true] {
        let fx = Fx::new();
        let target = CliTarget::LinuxX64;
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let quarantine = if in_deploy {
            fx.roots.deploy_dir.join(QUARANTINE_DIR)
        } else {
            fx.roots.install_dir.join(STAGING_DIR).join(QUARANTINE_DIR)
        };
        let live_before = live_pair(&fx);
        let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let journal_before = std::fs::read(&journal_path).unwrap();
        let first = std::fs::read_dir(&quarantine)
            .map(|d| d.count())
            .unwrap_or(0);
        fill_quarantine(&quarantine, 509 - first);
        let held = std::fs::read_dir(&quarantine).unwrap().count();
        assert_eq!(held, 509);
        let probes = fx.probe.calls();

        let err = run(&fx, &inst(&fx, target), &b).unwrap_err();
        assert!(
            matches!(&err, InstallError::RecoveryRequired(m) if m.contains("nearly full")),
            "{err}"
        );
        // Refused up front: the live pair, the journal and the quarantine are as they were.
        assert_eq!(live_pair(&fx), live_before);
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal_before);
        assert_eq!(std::fs::read_dir(&quarantine).unwrap().count(), held);
        assert_eq!(fx.probe.calls(), probes);

        for n in 0..3 {
            std::fs::remove_file(quarantine.join(format!("kept-{n}"))).unwrap();
        }
        assert_eq!(
            run(&fx, &inst(&fx, target), &b).unwrap().outcome,
            InstallOutcome::Updated
        );
    }
}

#[test]
fn an_interrupted_exchange_with_a_substituted_shadow_falls_back_to_the_previous_record() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let live_before = live_pair(&fx);
    let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
    let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let foreign = b"foreign bytes that are not a journal record".to_vec();
    let armed = Arc::new(AtomicBool::new(false));
    let failing = {
        let (shadow, foreign, armed) = (shadow.clone(), foreign.clone(), armed.clone());
        inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
            match p {
                Point::StageReceipt => return Fault::Errno(ENOSPC),
                Point::ClearCleanupEvidence => armed.store(true, Ordering::SeqCst),
                // After the shadow check, before the exchange: substitute it.
                Point::BeforeJournalExchange if armed.load(Ordering::SeqCst) => {
                    let other = shadow.with_extension("other");
                    std::fs::write(&other, &foreign).unwrap();
                    std::fs::rename(&other, &shadow).unwrap();
                }
                // The process dies before the published inode is checked.
                Point::AfterJournalExchange if armed.load(Ordering::SeqCst) => {
                    return Fault::Crash;
                }
                _ => {}
            }
            Fault::Pass
        }))))
    };
    assert_eq!(run(&fx, &failing, &b), Err(InstallError::Interrupted));
    // The substitute really is the journal now; the previous record is the shadow.
    assert_eq!(std::fs::read(&journal_path).unwrap(), foreign);
    assert!(JournalFile::parse(&std::fs::read(&shadow).unwrap()).is_ok());

    // Restart: the previous record is authoritative again and cleanup finishes.
    let fresh = inst(&fx, target);
    assert_eq!(fresh.recover_linux().unwrap(), None);
    let journal = fx.journal().unwrap();
    assert_eq!(journal.phase, Phase::Abandoned);
    assert!(journal.linux_staged.is_none());
    assert_eq!(live_pair(&fx), live_before);
    // The substitute is kept whole.
    let kept: Vec<_> = fx
        .deploy_quarantine()
        .into_iter()
        .filter(|n| n.starts_with("cli.journal.json.tmp."))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        std::fs::read(fx.roots.deploy_dir.join(QUARANTINE_DIR).join(&kept[0])).unwrap(),
        foreign
    );
    assert_eq!(
        run(&fx, &fresh, &b).unwrap().outcome,
        InstallOutcome::Updated
    );
}

#[test]
fn a_journal_copy_of_another_installation_in_the_shadow_is_kept_not_reused() {
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let live_before = live_pair(&fx);
    let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
    let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
    // A complete, valid record belonging to a different install path.
    let mut body = JournalFile::parse(&std::fs::read(&journal_path).unwrap())
        .unwrap()
        .body;
    body.new_receipt.install_path = "/somewhere/else/kanade".into();
    let copy = JournalFile::new(body).to_bytes();
    std::fs::write(&shadow, &copy).unwrap();
    std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o600)).unwrap();
    let copy_ino = ino(&shadow);

    assert_eq!(
        run(&fx, &inst(&fx, target), &b).unwrap().outcome,
        InstallOutcome::Updated
    );
    let kept: Vec<_> = fx
        .deploy_quarantine()
        .into_iter()
        .filter(|n| n.starts_with("cli.journal.json.tmp."))
        .collect();
    assert_eq!(kept.len(), 1);
    let kept = fx.roots.deploy_dir.join(QUARANTINE_DIR).join(&kept[0]);
    assert_eq!(ino(&kept), copy_ino);
    assert_eq!(std::fs::read(&kept).unwrap(), copy);
    assert_ne!(live_pair(&fx), live_before);
}

#[test]
fn a_damaged_committed_journal_is_reported_and_never_turned_back_into_a_rollback() {
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        run(&fx, &inst(&fx, target), &b).unwrap();
        // The shadow now holds the pre-commit record of the update.
        let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
        let previous = JournalFile::parse(&std::fs::read(&shadow).unwrap())
            .unwrap()
            .body;
        assert!(!previous.phase.is_terminal());
        let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
        std::fs::write(&journal_path, b"damaged").unwrap();
        std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let live_before = live_pair(&fx);

        for _ in 0..2 {
            assert!(matches!(
                inst(&fx, target).recover_linux(),
                Err(InstallError::JournalCorrupt(_))
            ));
            assert_eq!(std::fs::read(&journal_path).unwrap(), b"damaged");
            assert_eq!(live_pair(&fx), live_before);
        }
        assert_eq!(fx.exe().unwrap(), b.binary);
    }
}

#[test]
fn an_interrupted_exchange_while_the_pair_is_mixed_recovers_from_the_unverified_shadow() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for target in TARGETS {
        let fx = Fx::new();
        let a = build(&fx, target, "1.0.0").build();
        let b = build(&fx, target, "2.0.0").build();
        run(&fx, &inst(&fx, target), &a).unwrap();
        let live_before = live_pair(&fx);
        let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
        let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
        let foreign = b"foreign bytes that are not a journal record".to_vec();
        let armed = Arc::new(AtomicBool::new(false));
        let failing = {
            let (shadow, foreign, armed) = (shadow.clone(), foreign.clone(), armed.clone());
            inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
                match p {
                    // The executable is already exchanged; the receipt is not.
                    Point::BeforePhase(Phase::Swapped) => armed.store(true, Ordering::SeqCst),
                    Point::BeforeJournalExchange if armed.load(Ordering::SeqCst) => {
                        let other = shadow.with_extension("other");
                        std::fs::write(&other, &foreign).unwrap();
                        std::fs::rename(&other, &shadow).unwrap();
                    }
                    Point::AfterJournalExchange if armed.load(Ordering::SeqCst) => {
                        return Fault::Crash;
                    }
                    _ => {}
                }
                Fault::Pass
            }))))
        };
        assert_eq!(run(&fx, &failing, &b), Err(InstallError::Interrupted));
        assert_eq!(std::fs::read(&journal_path).unwrap(), foreign);
        // Mixed pair: new executable, old receipt.
        let mixed = live_pair(&fx);
        assert_eq!(mixed.exe.as_ref().unwrap().1, b.binary);
        assert_eq!(mixed.receipt, live_before.receipt);

        // Restart: the unverified shadow is the previous record; it is adopted
        // and the interrupted transaction is rolled back to the old pair.
        let fresh = inst(&fx, target);
        assert!(fresh.recover_linux().unwrap().is_some());
        assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
        assert_eq!(live_pair(&fx), live_before);
        let kept: Vec<_> = fx
            .deploy_quarantine()
            .into_iter()
            .filter(|n| n.starts_with("cli.journal.json.tmp."))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            std::fs::read(fx.roots.deploy_dir.join(QUARANTINE_DIR).join(&kept[0])).unwrap(),
            foreign
        );
        assert_eq!(
            run(&fx, &fresh, &b).unwrap().outcome,
            InstallOutcome::Updated
        );
    }
}

#[test]
fn a_saved_journal_copy_of_the_same_installation_in_the_shadow_is_kept_not_reused() {
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
    // A valid record of this very installation, saved by someone else under
    // the shadow name with an ordinary private mode (a different inode).
    let copy = std::fs::read(fx.roots.deploy_dir.join(JOURNAL_NAME)).unwrap();
    let other = shadow.with_extension("saved");
    std::fs::write(&other, &copy).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
    let saved_ino = ino(&other);
    std::fs::rename(&other, &shadow).unwrap();

    assert_eq!(
        run(&fx, &inst(&fx, target), &b).unwrap().outcome,
        InstallOutcome::Updated
    );
    let kept: Vec<_> = fx
        .deploy_quarantine()
        .into_iter()
        .filter(|n| n.starts_with("cli.journal.json.tmp."))
        .collect();
    assert_eq!(kept.len(), 1);
    let kept = fx.roots.deploy_dir.join(QUARANTINE_DIR).join(&kept[0]);
    assert_eq!(ino(&kept), saved_ino);
    assert_eq!(std::fs::read(&kept).unwrap(), copy);
}

#[test]
fn a_journal_publication_whose_superseded_mark_fails_is_undone_not_left_ambiguous() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let live_before = live_pair(&fx);
    let armed = Arc::new(AtomicBool::new(false));
    let failing = {
        let armed = armed.clone();
        inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| match p {
            Point::BeforePhase(Phase::Committed) => {
                armed.store(true, Ordering::SeqCst);
                Fault::Pass
            }
            // Only the commit publication cannot be marked.
            Point::MarkSuperseded if armed.swap(false, Ordering::SeqCst) => Fault::Errno(libc::EIO),
            _ => Fault::Pass,
        }))))
    };
    // The commit was not durably published as verified, so the update is
    // treated as not committed and rolled back; nothing is left half-marked.
    let err = run(&fx, &failing, &b).unwrap_err();
    assert!(matches!(err, InstallError::RolledBack { .. }), "{err}");
    assert_eq!(live_pair(&fx), live_before);
    assert_eq!(fx.journal().unwrap().phase, Phase::RolledBack);
    // A later retry works, and damage after a verified commit is only reported.
    assert_eq!(
        run(&fx, &inst(&fx, target), &b).unwrap().outcome,
        InstallOutcome::Updated
    );
    let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
    assert_eq!(
        std::fs::metadata(&shadow).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn a_record_rewritten_in_place_before_the_exchange_is_not_published() {
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let target = CliTarget::LinuxX64;
    let fx = Fx::new();
    let a = build(&fx, target, "1.0.0").build();
    let b = build(&fx, target, "2.0.0").build();
    run(&fx, &inst(&fx, target), &a).unwrap();
    let live_before = live_pair(&fx);
    let shadow = fx.roots.deploy_dir.join("cli.journal.json.tmp");
    let journal_path = fx.roots.deploy_dir.join(JOURNAL_NAME);
    let armed = Arc::new(AtomicBool::new(false));
    let failing = {
        let (shadow, armed) = (shadow.clone(), armed.clone());
        inst(&fx, target).with_faults(Box::new(Hook(Box::new(move |p| {
            match p {
                Point::StageReceipt => return Fault::Errno(ENOSPC),
                Point::ClearCleanupEvidence => armed.store(true, Ordering::SeqCst),
                // Same inode, same length, different bytes.
                Point::BeforeJournalExchange if armed.load(Ordering::SeqCst) => {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&shadow)
                        .unwrap();
                    file.write_all_at(b"{\"tampered\":true}", 0).unwrap();
                }
                _ => {}
            }
            Fault::Pass
        }))))
    };
    assert!(run(&fx, &failing, &b).is_err());
    // The previous record is still authoritative and readable; the evidence
    // it carries was not dropped by a publication that could not be verified.
    let journal = fx.journal().unwrap();
    assert_eq!(journal.phase, Phase::Abandoned);
    assert!(journal.linux_staged.is_some());
    assert!(JournalFile::parse(&std::fs::read(&journal_path).unwrap()).is_ok());
    assert_eq!(live_pair(&fx), live_before);

    // Restart finishes the cleanup and publishes a verified record.
    assert_eq!(inst(&fx, target).recover_linux().unwrap(), None);
    assert!(fx.journal().unwrap().linux_staged.is_none());
    assert_eq!(live_pair(&fx), live_before);
}
