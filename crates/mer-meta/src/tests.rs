use crate::*;
use mer_core::{Digest, EntryOp, EntryRec, EntryRole};
use std::collections::BTreeMap;

const A: EntryRole = EntryRole::Artifact;

fn meta_with_repo() -> (Meta, i64) {
    let m = Meta::open_in_memory().unwrap();
    let id = m.write(|t| Ok(t.repo_create("r", "raw")?.id)).unwrap();
    (m, id)
}

fn blob(t: &Tx, body: &str) -> Digest {
    let d = Digest::of(body.as_bytes());
    t.blob_present(&d, body.len() as u64, 0).unwrap();
    d
}

/// Build one sealed snapshot from (path, Some(body)) puts and (path, None) removals.
fn snap(m: &Meta, repo: i64, changes: &[(&str, Option<&str>)]) -> u64 {
    m.write(|t| {
        let seq = t.snapshot_begin(repo, 0)?;
        for (path, body) in changes {
            match body {
                Some(b) => {
                    let d = blob(t, b);
                    t.put_entry(repo, seq, path, A, &d)?;
                }
                None => {
                    t.remove_entry(repo, seq, path)?;
                }
            }
        }
        t.snapshot_seal(repo, seq, None, 0)?;
        Ok(seq)
    })
    .unwrap()
}

fn view(m: &Meta, repo: i64, seq: u64) -> BTreeMap<String, Digest> {
    m.read(|t| Ok(t.entries_at(repo, seq)?.into_iter().map(|e| (e.path, e.digest)).collect())).unwrap()
}

fn want(pairs: &[(&str, &str)]) -> BTreeMap<String, Digest> {
    pairs.iter().map(|(p, b)| (p.to_string(), Digest::of(b.as_bytes()))).collect()
}

#[test]
fn every_snapshot_stays_readable_as_it_was() {
    let (m, r) = meta_with_repo();
    let s1 = snap(&m, r, &[("a", Some("a1")), ("b", Some("b1"))]);
    let s2 = snap(&m, r, &[("a", Some("a2")), ("c", Some("c1"))]);
    let s3 = snap(&m, r, &[("b", None), ("c", Some("c2"))]);
    assert_eq!((s1, s2, s3), (1, 2, 3));
    assert_eq!(view(&m, r, 1), want(&[("a", "a1"), ("b", "b1")]));
    assert_eq!(view(&m, r, 2), want(&[("a", "a2"), ("b", "b1"), ("c", "c1")]));
    assert_eq!(view(&m, r, 3), want(&[("a", "a2"), ("c", "c2")]));
    m.read(|t| {
        assert_eq!(t.lookup(r, 1, "a")?.unwrap().digest, Digest::of(b"a1"));
        assert_eq!(t.lookup(r, 3, "a")?.unwrap().digest, Digest::of(b"a2"));
        assert!(t.lookup(r, 3, "b")?.is_none());
        assert!(t.lookup(r, 1, "c")?.is_none());
        let head = t.snapshot_head(r)?.unwrap();
        assert_eq!((head.seq, head.entry_count, head.total_bytes), (3, 2, 4));
        Ok(())
    })
    .unwrap();
}

#[test]
fn sealed_snapshots_are_immutable_and_one_build_at_a_time() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("1"))]);
    let err = m.write(|t| {
        let d = blob(t, "2");
        t.put_entry(r, 1, "a", A, &d)
    });
    assert!(matches!(err, Err(MetaError::Conflict(_))));
    m.write(|t| t.snapshot_begin(r, 0)).unwrap();
    assert!(matches!(m.write(|t| t.snapshot_begin(r, 0)), Err(MetaError::Conflict(_))));
}

#[test]
fn entries_need_a_stored_blob_and_a_safe_path() {
    let (m, r) = meta_with_repo();
    m.write(|t| {
        let seq = t.snapshot_begin(r, 0)?;
        assert!(matches!(
            t.put_entry(r, seq, "a", A, &Digest::of(b"never stored")),
            Err(MetaError::Invalid(_))
        ));
        let d = blob(t, "x");
        assert!(matches!(t.put_entry(r, seq, "../etc/passwd", A, &d), Err(MetaError::Core(_))));
        Ok(())
    })
    .unwrap();
}

#[test]
fn putting_a_value_back_leaves_no_trace() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("1")), ("b", Some("1"))]);
    m.write(|t| {
        let seq = t.snapshot_begin(r, 0)?;
        let one = blob(t, "1");
        let two = blob(t, "2");
        assert!(t.put_entry(r, seq, "a", A, &two)?);
        assert!(t.put_entry(r, seq, "a", A, &one)?); // back to the old value
        assert!(t.remove_entry(r, seq, "b")?);
        assert!(t.put_entry(r, seq, "b", A, &one)?); // removed then restored
        assert!(!t.put_entry(r, seq, "a", A, &one)?); // already there
        assert_eq!(t.snapshot_mutations(r, seq)?, 0);
        t.snapshot_seal(r, seq, None, 0)?;
        assert!(t.diff(r, 1, 2)?.is_empty());
        Ok(())
    })
    .unwrap();
    assert_eq!(view(&m, r, 2), view(&m, r, 1));
}

#[test]
fn abort_is_an_exact_undo() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("1")), ("b", Some("1"))]);
    let before = view(&m, r, 1);
    m.write(|t| {
        let seq = t.snapshot_begin(r, 0)?;
        let d = blob(t, "2");
        t.put_entry(r, seq, "a", A, &d)?;
        t.put_entry(r, seq, "new", A, &d)?;
        t.remove_entry(r, seq, "b")?;
        t.snapshot_abort(r, seq)
    })
    .unwrap();
    assert_eq!(view(&m, r, 1), before);
    // The aborted seq is not reused and the next snapshot builds on the old state.
    let s = snap(&m, r, &[("c", Some("3"))]);
    assert_eq!(s, 3);
    assert_eq!(view(&m, r, 3), want(&[("a", "1"), ("b", "1"), ("c", "3")]));
    m.read(|t| {
        assert_eq!(t.snapshot_get(r, 2)?.unwrap().state, SnapState::Aborted);
        Ok(())
    })
    .unwrap();
}

/// Applying diff(from, to) to the view at `from` must give the view at `to`,
/// for every pair, over a random history.
#[test]
fn diff_matches_brute_force_on_random_history() {
    let (m, r) = meta_with_repo();
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let mut last = 0;
    for _ in 0..25 {
        let mut changes: Vec<(String, Option<String>)> = Vec::new();
        for _ in 0..(1 + next(6)) {
            let path = format!("dir{}/f{}", next(3), next(8));
            let body = if next(4) == 0 { None } else { Some(format!("v{}", next(5))) };
            changes.push((path, body));
        }
        let borrowed: Vec<(&str, Option<&str>)> =
            changes.iter().map(|(p, b)| (p.as_str(), b.as_deref())).collect();
        last = snap(&m, r, &borrowed);
    }
    for from in 0..=last {
        for to in from..=last {
            let mut state: BTreeMap<String, EntryRec> = m
                .read(|t| Ok(t.entries_at(r, from)?.into_iter().map(|e| (e.path.clone(), e)).collect()))
                .unwrap();
            let ops = m.read(|t| t.diff(r, from, to)).unwrap();
            let paths: Vec<&str> = ops.iter().map(|o| o.path()).collect();
            let mut sorted = paths.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(paths, sorted, "ops sorted, one per path");
            for op in ops {
                match op {
                    EntryOp::Put(e) => {
                        assert_ne!(state.get(&e.path), Some(&e), "no-op put in diff {from}->{to}");
                        state.insert(e.path.clone(), e);
                    }
                    EntryOp::Del { path } => {
                        assert!(state.remove(&path).is_some(), "delete of absent path {from}->{to}");
                    }
                }
            }
            let target: BTreeMap<String, EntryRec> = m
                .read(|t| Ok(t.entries_at(r, to)?.into_iter().map(|e| (e.path.clone(), e)).collect()))
                .unwrap();
            assert_eq!(state, target, "diff {from}->{to}");
        }
    }
}

#[test]
fn publish_needs_approval_and_rollback_is_a_pointer_move() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("1"))]);
    snap(&m, r, &[("a", Some("2"))]);
    m.write(|t| {
        // Not approved yet: cannot go live.
        assert!(matches!(t.publish(r, 1, PublishKind::Publish, 0), Err(MetaError::Conflict(_))));
        t.snapshot_decide(r, 1, true)?;
        t.snapshot_decide(r, 2, true)?;
        assert_eq!(t.publish(r, 1, PublishKind::Publish, 0)?.generation, 1);
        let p = t.publish(r, 2, PublishKind::Publish, 0)?;
        assert_eq!((p.seq, p.prev_seq, p.generation), (2, Some(1), 2));
        // Going backwards through "publish" is refused; it must be a rollback.
        assert!(matches!(t.publish(r, 1, PublishKind::Publish, 0), Err(MetaError::Conflict(_))));
        let p = t.publish(r, 1, PublishKind::Rollback, 0)?;
        assert_eq!((p.seq, p.prev_seq, p.kind.as_str()), (1, Some(2), "rollback"));
        assert!(matches!(t.publish(r, 2, PublishKind::Rollback, 0), Err(MetaError::Conflict(_))));
        Ok(())
    })
    .unwrap();
}

#[test]
fn rejected_snapshot_can_never_go_live() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("1"))]);
    m.write(|t| {
        t.snapshot_decide(r, 1, false)?;
        assert!(matches!(t.publish(r, 1, PublishKind::Publish, 0), Err(MetaError::Conflict(_))));
        assert!(matches!(t.snapshot_decide(r, 1, true), Err(MetaError::Conflict(_))));
        Ok(())
    })
    .unwrap();
}

#[test]
fn gc_only_takes_unreferenced_blobs_after_the_grace_period() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("kept")), ("b", Some("old"))]);
    snap(&m, r, &[("b", Some("new"))]);
    let loose = m.write(|t| Ok(blob(t, "never referenced"))).unwrap();
    m.write(|t| {
        // "old" is still part of snapshot 1, so only the loose blob is orphaned.
        assert_eq!(t.gc_mark(1000)?, 1);
        assert!(t.gc_claim(999, 100)?.is_empty(), "inside grace period");
        Ok(())
    })
    .unwrap();
    // A reference appearing before the sweep rescues the blob.
    m.write(|t| {
        t.blob_ref_add("test", &loose)?;
        assert_eq!(t.gc_mark(2000)?, 0);
        t.blob_ref_clear("test")?;
        assert_eq!(t.gc_mark(3000)?, 1);
        Ok(())
    })
    .unwrap();
    m.write(|t| {
        let claimed = t.gc_claim(3000, 100)?;
        assert_eq!(claimed, vec![loose]);
        assert_eq!(t.gc_deleting()?, vec![loose]);
        // While it is being deleted nobody can resurrect the row half-way.
        assert!(matches!(t.blob_present(&loose, 16, 0), Err(MetaError::Busy(_))));
        t.gc_finish(&loose)?;
        assert!(t.blob_get(&loose)?.is_none());
        assert!(t.blob_is_present(&Digest::of(b"old"))?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn compaction_frees_old_versions_but_keeps_later_snapshots_exact() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("a1")), ("b", Some("b1"))]);
    snap(&m, r, &[("a", Some("a2"))]);
    snap(&m, r, &[("b", None)]);
    let v2 = view(&m, r, 2);
    let v3 = view(&m, r, 3);
    m.write(|t| {
        t.snapshot_decide(r, 2, true)?;
        t.publish(r, 2, PublishKind::Publish, 0)?;
        // Snapshot 2 is live: history cannot be cut above it.
        assert!(matches!(t.compact(r, 3), Err(MetaError::Conflict(_))));
        assert_eq!(t.compact(r, 2)?, 1); // the a1 interval
        assert_eq!(t.snapshot_get(r, 1)?.unwrap().state, SnapState::Retired);
        assert_eq!(t.gc_mark(10)?, 1); // a1 is now unreferenced, b1 is still in snapshot 2
        assert_eq!(t.gc_claim(10, 10)?, vec![Digest::of(b"a1")]);
        Ok(())
    })
    .unwrap();
    assert_eq!(view(&m, r, 2), v2);
    assert_eq!(view(&m, r, 3), v3);
}

#[test]
fn usage_counts_each_live_blob_once() {
    let (m, r) = meta_with_repo();
    snap(&m, r, &[("a", Some("12345")), ("copy-of-a", Some("12345")), ("b", Some("xy"))]);
    snap(&m, r, &[("b", None)]);
    assert_eq!(m.read(|t| t.repo_usage(r)).unwrap(), 5);
}

#[test]
fn audit_log_detects_tampering() {
    let m = Meta::open_in_memory().unwrap();
    m.write(|t| {
        t.audit(1, "alice", "publish", "repo r seq 1")?;
        t.audit(2, "bob", "rollback", "repo r seq 1")?;
        t.audit(3, "alice", "gc", "")?;
        assert_eq!(t.audit_verify()?, Ok(3));
        Ok(())
    })
    .unwrap();
    m.write(|t| {
        t.raw_execute("UPDATE audit_log SET actor = 'mallory' WHERE seq = 2")?;
        assert_eq!(t.audit_verify()?, Err(2));
        Ok(())
    })
    .unwrap();
    let m = Meta::open_in_memory().unwrap();
    m.write(|t| {
        t.audit(1, "a", "x", "")?;
        t.audit(2, "a", "y", "")?;
        t.audit(3, "a", "z", "")?;
        t.raw_execute("DELETE FROM audit_log WHERE seq = 2")?;
        assert_eq!(t.audit_verify()?, Err(2));
        Ok(())
    })
    .unwrap();
}

#[test]
fn failed_transaction_changes_nothing_and_data_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta.db");
    {
        let m = Meta::open(&path).unwrap();
        let r = m.write(|t| Ok(t.repo_create("r", "raw")?.id)).unwrap();
        snap(&m, r, &[("a", Some("1"))]);
        let res: Result<()> = m.write(|t| {
            let seq = t.snapshot_begin(r, 0)?;
            let d = blob(t, "2");
            t.put_entry(r, seq, "a", A, &d)?;
            Err(MetaError::Invalid("simulated failure".into()))
        });
        assert!(res.is_err());
        assert!(m.read(|t| t.snapshot_building(r)).unwrap().is_none());
    }
    let m = Meta::open(&path).unwrap();
    let r = m.read(|t| Ok(t.repo_require("r")?.id)).unwrap();
    assert_eq!(view(&m, r, 1), want(&[("a", "1")]));
    assert!(!m.read(|t| t.blob_is_present(&Digest::of(b"2"))).unwrap());
}

#[test]
fn misses_are_counted_and_ranked() {
    let m = Meta::open_in_memory().unwrap();
    m.write(|t| {
        t.miss_record("pypi", "requests/2.99.0", 1)?;
        t.miss_record("pypi", "requests/2.99.0", 5)?;
        t.miss_record("npm", "left-pad", 2)?;
        let l = t.miss_list(10)?;
        assert_eq!(l[0].path, "requests/2.99.0");
        assert_eq!((l[0].count, l[0].last_at), (2, 5));
        assert_eq!(l.len(), 2);
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_version_2_database_with_data_is_upgraded_to_sources_jobs_and_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta.db");
    {
        // A database as 1.1 left it: schema 2 with a repo and a user in it.
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(&format!("BEGIN;\n{}\nPRAGMA user_version = 1;\nCOMMIT;", include_str!("schema.sql"))).unwrap();
        c.execute_batch(&format!("BEGIN;\n{}\nPRAGMA user_version = 2;\nCOMMIT;", include_str!("migration_2.sql"))).unwrap();
        c.execute("INSERT INTO repo (name, format) VALUES ('pypi', 'pypi')", []).unwrap();
        c.execute("INSERT INTO user (name, pw_hash, role, created_at) VALUES ('admin', 'x', 'admin', 1)", []).unwrap();
    }
    let m = Meta::open(&path).unwrap();
    let version: i64 = m.read(|t| Ok(t.c.query_row("PRAGMA user_version", [], |r| r.get(0))?)).unwrap();
    assert_eq!(version, 5);
    assert_eq!(m.read(|t| t.repo_get("pypi")).unwrap().unwrap().stale_after_days, None, "no age limit by default");
    let repo = m.read(|t| t.repo_get("pypi")).unwrap().expect("repo survives");
    assert!(m.read(|t| t.user_get("admin")).unwrap().is_some(), "user survives");

    m.write(|t| t.source_set(repo.id, r#"{"requirements":["idna"]}"#, 5, "admin")).unwrap();
    m.write(|t| t.source_set(repo.id, r#"{"requirements":["flask"]}"#, 6, "olga")).unwrap();
    let s = m.read(|t| t.source_get(repo.id)).unwrap().unwrap();
    assert_eq!((s.repo.as_str(), s.spec.as_str(), s.updated_by.as_str()), ("pypi", r#"{"requirements":["flask"]}"#, "olga"));

    let a = m.write(|t| t.job_create("sync", "pypi", "[]", "olga", 10)).unwrap();
    let b = m.write(|t| t.job_create("seal", "-", "[]", "olga", 11)).unwrap();
    let taken = m.write(|t| t.job_take(12)).unwrap().unwrap();
    assert_eq!((taken.id, taken.state.as_str(), taken.started_at), (a, "running", Some(12)));
    assert!(m.write(|t| t.job_cancel_not_running(b, 13)).unwrap());
    m.write(|t| t.job_log(a, &"x".repeat(MAX_JOB_LOG + 10))).unwrap();
    assert_eq!(m.read(|t| t.job_get(a)).unwrap().unwrap().log.len(), MAX_JOB_LOG, "logs are capped");
    // A restart: what was running is interrupted, never left running.
    assert_eq!(m.write(|t| t.jobs_interrupt_running(20)).unwrap(), 1);
    let list = m.read(|t| t.job_list(10)).unwrap();
    assert_eq!(list.iter().map(|j| (j.id, j.state.as_str())).collect::<Vec<_>>(), [(b, "cancelled"), (a, "interrupted")]);
    assert!(list.iter().all(|j| j.log.is_empty()), "lists leave the logs out");
    assert_eq!(clip_log("é"), "é");

    // A job left running (its end could not be written) no longer holds
    // back its repository once cancelled; a queued one is cancelled.
    let c = m.write(|t| t.job_create("sync", "npm", "[]", "olga", 30)).unwrap();
    let d = m.write(|t| t.job_create("sync", "npm", "[]", "olga", 31)).unwrap();
    assert_eq!(m.write(|t| t.job_take(32)).unwrap().unwrap().id, c);
    assert!(m.read(|t| t.job_active("sync", "npm")).unwrap());
    assert!(m.write(|t| t.job_cancel_not_running(c, 33)).unwrap());
    assert!(m.write(|t| t.job_cancel_not_running(d, 33)).unwrap());
    assert!(!m.write(|t| t.job_cancel_not_running(d, 34)).unwrap(), "ended already");
    assert!(!m.read(|t| t.job_active("sync", "npm")).unwrap());
    let state = |id| m.read(|t| t.job_get(id)).unwrap().unwrap().state;
    assert_eq!((state(c).as_str(), state(d).as_str()), ("interrupted", "cancelled"));
}

#[test]
fn schedules_come_due_and_remember_their_runs() {
    let dir = tempfile::tempdir().unwrap();
    let m = Meta::open(dir.path().join("meta.db")).unwrap();
    let spec = ScheduleSpec { repos: r#"["pypi"]"#, rule: r#"{"kind":"every","hours":6}"#, seal: true, enabled: true, next_at: Some(100) };
    let a = m.write(|t| t.schedule_create(&spec, 1, "olga")).unwrap();
    let b = m.write(|t| t.schedule_create(&ScheduleSpec { enabled: false, next_at: None, ..spec.clone() }, 1, "olga")).unwrap();
    assert!(m.read(|t| t.schedules_due(99)).unwrap().is_empty());
    assert_eq!(m.read(|t| t.schedules_due(100)).unwrap().iter().map(|s| s.id).collect::<Vec<_>>(), [a], "disabled ones never come due");

    m.write(|t| t.schedule_ran(a, 100, Some(500), "[7,8]", "")).unwrap();
    m.write(|t| t.schedule_ran(a, 150, None, "[9]", "npm has no source")).unwrap();
    let s = m.read(|t| t.schedule_get(a)).unwrap().unwrap();
    assert_eq!((s.last_at, s.next_at, s.last_jobs.as_str(), s.last_note.as_str(), s.seal), (Some(150), Some(500), "[9]", "npm has no source", true), "a run by hand keeps the next time");

    assert!(m.write(|t| t.schedule_update(b, &ScheduleSpec { enabled: true, next_at: Some(42), ..spec.clone() }, 2, "admin")).unwrap());
    assert_eq!(m.read(|t| t.schedule_get(b)).unwrap().unwrap().updated_by, "admin");
    assert!(m.write(|t| t.schedule_delete(b)).unwrap());
    assert!(!m.write(|t| t.schedule_update(b, &spec, 3, "admin")).unwrap());
    assert_eq!(m.read(|t| t.schedule_list()).unwrap().len(), 1);

    assert!(!m.read(|t| t.job_active("sync", "pypi")).unwrap());
    let j = m.write(|t| t.job_create("sync", "pypi", "[]", "schedule 1", 5)).unwrap();
    assert!(m.read(|t| t.job_active("sync", "pypi")).unwrap());
    m.write(|t| t.job_finish(j, "succeeded", Some(0), "", 6)).unwrap();
    assert!(!m.read(|t| t.job_active("sync", "pypi")).unwrap());

    // A running job is active but no longer waiting, so a retry asked for now is a new one.
    let k = m.write(|t| t.job_create("retry", "c", r#"["--out=/a b"]"#, "olga", 6)).unwrap();
    assert_eq!(m.read(|t| t.job_queued("retry", "c")).unwrap(), Some(k));
    assert!(m.read(|t| t.job_active_with_arg("retry", r#""--out=/a b""#)).unwrap());
    assert!(!m.read(|t| t.job_active_with_arg("retry", r#""--out=/a""#)).unwrap());
    assert_eq!(m.write(|t| t.job_take(6)).unwrap().map(|j| j.id), Some(k));
    assert_eq!(m.read(|t| t.job_queued("retry", "c")).unwrap(), None);
    assert!(m.read(|t| t.job_active("retry", "c")).unwrap());
    m.write(|t| t.job_finish(k, "succeeded", Some(0), "", 6)).unwrap();

    assert!(!m.read(|t| t.job_last_queued_is("seal")).unwrap());
    m.write(|t| t.job_create("seal", "bundle", "[]", "schedule 1", 7)).unwrap();
    assert!(m.read(|t| t.job_last_queued_is("seal")).unwrap());
    m.write(|t| t.job_create("sync", "npm", "[]", "olga", 8)).unwrap();
    assert!(!m.read(|t| t.job_last_queued_is("seal")).unwrap(), "a sync after the seal needs a seal after it");

    // Keep the newest 2 jobs; queued ones are never forgotten.
    for i in 0..4 {
        let id = m.write(|t| t.job_create("sync", "x", "[]", "olga", 10 + i)).unwrap();
        m.write(|t| t.job_finish(id, "succeeded", Some(0), "", 20)).unwrap();
    }
    assert_eq!(m.write(|t| t.jobs_prune(2)).unwrap(), 4, "finished jobs 1, 4 and 5 are beyond the newest two (6 and 7)");
    let left: Vec<String> = m.read(|t| t.job_list(100)).unwrap().iter().map(|j| j.state.clone()).collect();
    assert_eq!(left.iter().filter(|s| *s == "queued").count(), 2, "queued jobs stay: {left:?}");
}

/// Reads of a database file go through read-only connections: they see
/// every committed write, run while another read is open, and cannot write.
#[test]
fn readers_see_commits_and_cannot_write() {
    let dir = tempfile::tempdir().unwrap();
    let m = Meta::open(dir.path().join("meta.db")).unwrap();
    m.write(|t| t.repo_create("r", "raw").map(|_| ())).unwrap();
    assert!(m.read(|t| t.repo_get("r")).unwrap().is_some());
    // A read inside a read uses a second connection instead of waiting.
    let n = m.read(|_| m.read(|t| Ok(t.repo_list()?.len()))).unwrap();
    assert_eq!(n, 1);
    let tried = m.read(|t| t.miss_record("r", "x", 1));
    assert!(tried.is_err(), "a read closure must not be able to write");
    m.write(|t| t.miss_add("r", "x", 3, 1)).unwrap();
    assert_eq!(m.read(|t| t.miss_count()).unwrap(), 1);
    assert_eq!(m.read(|t| t.miss_list(10)).unwrap()[0].count, 3);
}

/// A reader never creates a database: one that went away stays away.
#[test]
fn readers_do_not_create_a_missing_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta.db");
    let m = Meta::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    // Each read in turn opens the next reader; all of them now fail to open
    // and the reads go through the writer.
    for _ in 0..READERS * 2 {
        let _ = m.read(|t| t.repo_list());
    }
    assert!(!path.exists(), "a reader made a new, empty database");
}

/// Clients choose the paths of wishes: however many new ones arrive, the
/// list stays within its cap, and wishes asked for more than once stay.
#[test]
fn the_wishlist_is_capped_and_keeps_what_was_asked_for_twice() {
    let m = Meta::open_in_memory().unwrap();
    m.write(|t| t.miss_add_capped(&[("pypi", "wanted", 2), ("pypi", "once", 1)], 10, 1)).unwrap();
    for round in 0..5i64 {
        let flood: Vec<String> = (0..25).map(|i| format!("junk/{round}/{i}")).collect();
        let batch: Vec<(&str, &str, u64)> = flood.iter().map(|p| ("pypi", p.as_str(), 1)).collect();
        let left_out = m.write(|t| t.miss_add_capped(&batch, 10, 10 + round)).unwrap();
        assert_eq!(left_out, 25 - 9, "room for nine, the tenth is the one asked for twice");
        assert_eq!(m.read(|t| t.miss_count()).unwrap(), 10);
    }
    let list = m.read(|t| t.miss_list(100)).unwrap();
    assert_eq!((list[0].path.as_str(), list[0].count), ("wanted", 2));
    assert!(!list.iter().any(|w| w.path == "once"), "the oldest asked for once went first");
    // A known wish is still counted when the list is full, and it is not
    // left out.
    let left_out = m.write(|t| t.miss_add_capped(&[("pypi", "wanted", 3), ("pypi", "new", 1)], 10, 20)).unwrap();
    assert_eq!(left_out, 0);
    let list = m.read(|t| t.miss_list(100)).unwrap();
    assert_eq!((list[0].path.as_str(), list[0].count), ("wanted", 5));
    assert!(list.iter().any(|w| w.path == "new"));
    // Every request is in the charts, kept or not.
    let hour = crate::hour_of(10);
    let charted: u64 = m.read(|t| t.history_range("misses", hour, hour + 1)).unwrap().iter().map(|p| p.value).sum();
    assert!(charted >= 2 + 1 + 125, "{charted}");
}

/// Made-up paths each asked for twice fill the list; new wishes are left
/// out, but only until a day after the junk was last asked for.
#[test]
fn junk_asked_for_twice_closes_the_wishlist_for_a_day_only() {
    let m = Meta::open_in_memory().unwrap();
    let junk: Vec<String> = (0..10).map(|i| format!("junk/{i}")).collect();
    let batch: Vec<(&str, &str, u64)> = junk.iter().map(|p| ("pypi", p.as_str(), 2)).collect();
    assert_eq!(m.write(|t| t.miss_add_capped(&batch, 10, 1_000)).unwrap(), 0);
    let left_out = m.write(|t| t.miss_add_capped(&[("pypi", "real", 1)], 10, 2_000)).unwrap();
    assert_eq!(left_out, 1, "full of wishes asked for twice, and recent");
    // Asked for again: still kept.
    m.write(|t| t.miss_add_capped(&[("pypi", "junk/0", 1)], 10, 1_000 + WISH_KEPT_MS)).unwrap();
    let later = 1_000 + WISH_KEPT_MS + 1;
    assert_eq!(m.write(|t| t.miss_add_capped(&[("pypi", "real", 1)], 10, later)).unwrap(), 0);
    let list = m.read(|t| t.miss_list(100)).unwrap();
    assert_eq!(list.len(), 10);
    assert!(list.iter().any(|w| w.path == "real") && list.iter().any(|w| w.path == "junk/0"));
}
