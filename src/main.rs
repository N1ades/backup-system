mod archive;
mod config;
mod naming;
mod project;
mod restore;
mod snapshot;
mod storage;
mod telegram;
mod tui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use humansize::{format_size, DECIMAL};
use project::{build_gitignore, discover_projects, plan_backup};
use std::time::Instant;

#[derive(Parser)]
#[command(name = "backup-system")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Scan,
    Audit,
    /// Pack the whole server into one snapshot archive and upload it
    Run {
        /// Build the archive into DOWNLOAD_DIR and skip upload/retention/notification
        #[arg(long)]
        dry_run: bool,
        /// Refuse to publish a ZIP if a previously selected file cannot be fully captured
        #[arg(long)]
        strict: bool,
    },
    /// Print the snapshot tree (what is included and what is skipped)
    Tree,
    Tui,
    /// Stream stdin into one object `SERVER__NAME--TIMESTAMP.EXT`, then apply retention.
    /// Nothing is written to local disk. Prints the object key and byte count.
    Put {
        /// Chain level for the object, e.g. `dropcat-db`
        name: String,
        /// Extension of the streamed content, e.g. `dump` or `tar`
        #[arg(long, default_value = "bin")]
        ext: String,
    },
    /// Stream one object to stdout, e.g. `get KEY | pg_restore ...` or a checksum readback
    Get {
        key: String,
    },
}

fn print_scan(projects: &[project::Project]) {
    for p in projects.iter() {
        let depth = p.chain(projects).len() - 1;
        println!("{}{} -> {}", "  ".repeat(depth), p.name, p.root.display());
    }
}

fn run_audit(cfg: &Config, projects: &[project::Project]) -> Result<()> {
    for (idx, p) in projects.iter().enumerate() {
        let gi = build_gitignore(p, projects)?;
        let plan = plan_backup(idx, projects, &gi, cfg);
        let chain = p.chain(projects).join(" / ");
        println!("\n== {chain} ==");
        println!(
            "  files: {}  total size: {}",
            plan.files.len(),
            format_size(plan.total_size, DECIMAL)
        );
        for w in &plan.warnings {
            println!("  ! {w}");
        }

        let mut biggest: Vec<&project::PlannedFile> = plan.files.iter().collect();
        biggest.sort_by(|a, b| b.size.cmp(&a.size));
        if !biggest.is_empty() {
            println!("  largest files:");
            for pf in biggest.into_iter().take(5) {
                println!(
                    "    {} ({})",
                    pf.relative.display(),
                    format_size(pf.size, DECIMAL)
                );
            }
        }
    }
    Ok(())
}

async fn run_backup(
    cfg: &Config,
    projects: &[project::Project],
    dry_run: bool,
    policy: archive::ArchivePolicy,
) -> Result<()> {
    let snap = snapshot::collect(cfg, projects)?;
    run_snapshot(cfg, &snap, dry_run, policy).await
}

async fn run_snapshot(
    cfg: &Config,
    snap: &snapshot::Snapshot,
    dry_run: bool,
    policy: archive::ArchivePolicy,
) -> Result<()> {
    let started = Instant::now();
    if snap.files.is_empty() {
        println!("nothing to back up");
        return Ok(());
    }

    let filename = naming::archive_filename(&cfg.server_name, &[])?;
    let tree = snapshot::render_tree(cfg, snap, &filename);
    let archive_path = if dry_run {
        cfg.download_dir.join(&filename)
    } else {
        std::env::temp_dir().join(&filename)
    };
    let archive_warnings = archive::write_zip_with_policy(
        &snap.files,
        &[("_snapshot/TREE.txt", tree.as_bytes())],
        &archive_path,
        policy,
    )?;
    let zip_size = std::fs::metadata(&archive_path)?.len();

    let skipped = snapshot::skipped_by_category(snap);
    let skipped_total: u64 = skipped.values().sum();
    let size = format_size(snap.total_size, DECIMAL);
    let packed = format_size(zip_size, DECIMAL);
    println!(
        "snapshot {filename}: {} files, {size} ({packed} packed), {skipped_total} entries skipped",
        snap.files.len()
    );
    for (category, n) in &skipped {
        println!("  ! {n} x {category}");
    }
    println!("  (full tree with skipped entries is in _snapshot/TREE.txt inside the archive)");
    for w in &archive_warnings {
        println!("  ! {w}");
    }

    if dry_run {
        println!(
            "dry run: kept {} locally, nothing uploaded",
            archive_path.display()
        );
        return Ok(());
    }

    let bucket = storage::bucket(cfg)?;
    storage::upload_file(&bucket, &archive_path, &filename).await?;
    let _ = std::fs::remove_file(&archive_path);
    println!(
        "uploaded {filename} in {:.1}s",
        started.elapsed().as_secs_f32()
    );

    apply_retention(cfg, &bucket, &filename).await?;

    let used = storage::used_bytes(&bucket).await.unwrap_or(0);
    let text = format!(
        "Server snapshot: {filename}\n{} files, {size} ({packed} packed), {skipped_total} entries skipped\n\nstorage used: {}",
        snap.files.len(),
        format_size(used, DECIMAL)
    );
    telegram::notify(cfg, &text).await?;

    Ok(())
}

async fn run_put(cfg: &Config, name: &str, ext: &str) -> Result<()> {
    let key = naming::object_name(&cfg.server_name, &[name.to_string()], ext)?;
    let bucket = storage::bucket(cfg)?;
    let bytes = storage::upload_stream(&bucket, &mut tokio::io::stdin(), &key).await?;
    // Machine-readable result for the caller (one JSON line on stdout).
    println!("{{\"key\":\"{key}\",\"bytes\":{bytes}}}");
    apply_retention(cfg, &bucket, &key).await
}

fn retention_candidates(
    cfg: &Config,
    objects: Vec<storage::RemoteObject>,
    current: &str,
) -> Vec<String> {
    let Some(submitted) = naming::parse_archive_filename(current) else {
        return Vec::new();
    };
    if !submitted.matches_server(&cfg.server_name)
        || submitted.time(cfg.timezone).is_none()
        || !objects.iter().any(|obj| obj.key == current)
    {
        return Vec::new();
    }
    let keep = cfg.keep_for(&submitted.logical_chain());
    if keep == 0 {
        return Vec::new();
    }

    // Only the chain/extension just successfully uploaded by this host can be
    // pruned. Retired project chains and any other server's policy stay untouched.
    let mut seen = std::collections::HashSet::new();
    let mut group = Vec::new();
    for obj in objects {
        let Some(p) = naming::parse_archive_filename(&obj.key) else {
            continue;
        };
        if p.server != submitted.server || p.chain != submitted.chain || p.ext != submitted.ext {
            continue;
        }
        // Old names can have been collapsed by earlier sanitize(); preserve
        // ambiguous legacy history rather than guessing which logical owner owns it.
        if obj.key != current
            && submitted.is_current_format()
            && !p.is_current_format()
            && !p.legacy_identity_unambiguous()
        {
            continue;
        }
        if let Some(time) = p.time(cfg.timezone) {
            if seen.insert(obj.key.clone()) {
                group.push((time, obj.key));
            }
        }
    }
    group.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    group
        .into_iter()
        .skip(keep)
        // A host clock rollback must never immediately delete its fresh backup.
        .filter_map(|(_, key)| (key != current).then_some(key))
        .collect()
}

async fn apply_retention(cfg: &Config, bucket: &s3::bucket::Bucket, current: &str) -> Result<()> {
    let objects = storage::list_all(bucket).await?;
    if !objects.iter().any(|obj| obj.key == current) {
        eprintln!(
            "retention skipped: freshly verified upload is not visible in bucket listing yet"
        );
        return Ok(());
    }
    for stale_key in retention_candidates(cfg, objects, current) {
        storage::delete_object(bucket, &stale_key).await?;
        eprintln!("removed old backup {}", stale_key);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load()?;
    let projects = discover_projects(&cfg.backup_root);

    if projects.is_empty()
        && !matches!(
            cli.command,
            Command::Tui | Command::Put { .. } | Command::Get { .. }
        )
    {
        println!(
            "no .backup markers found under {}",
            cfg.backup_root.display()
        );
        return Ok(());
    }

    match cli.command {
        Command::Scan => print_scan(&projects),
        Command::Audit => run_audit(&cfg, &projects)?,
        Command::Run { dry_run, strict } => {
            run_backup(
                &cfg,
                &projects,
                dry_run,
                if strict {
                    archive::ArchivePolicy::Strict
                } else {
                    archive::ArchivePolicy::BestEffort
                },
            )
            .await?
        }
        Command::Tree => {
            let snap = snapshot::collect(&cfg, &projects)?;
            print!("{}", snapshot::render_tree(&cfg, &snap, "(preview)"));
        }
        Command::Tui => tui::run(&cfg).await?,
        Command::Put { name, ext } => run_put(&cfg, &name, &ext).await?,
        Command::Get { key } => {
            let bucket = storage::bucket(&cfg)?;
            storage::download_to(&bucket, &key, &mut tokio::io::stdout()).await?;
        }
    }

    Ok(())
}
#[cfg(test)]
mod retention_tests {
    use super::*;
    use std::collections::HashMap;
    fn config() -> Config {
        Config {
            backup_root: ".".into(),
            download_dir: ".".into(),
            server_name: "alpha".into(),
            timezone: chrono_tz::UTC,
            s3_endpoint: "unused".into(),
            s3_region: "unused".into(),
            s3_bucket: "unused".into(),
            s3_access_key: "unused".into(),
            s3_secret_key: "unused".into(),
            s3_path_style: true,
            max_file_size_mb: 10,
            max_dir_file_count: 2000,
            retention_keep: 1,
            retention_keep_overrides: HashMap::new(),
            telegram_bot_token: None,
            telegram_chat_id: None,
        }
    }
    fn objects(keys: &[&str]) -> Vec<storage::RemoteObject> {
        keys.iter()
            .map(|key| storage::RemoteObject {
                key: (*key).into(),
                size: 100,
            })
            .collect()
    }

    #[test]
    fn snapshot_prune_leaves_other_hosts_and_inactive_chains_untouched() {
        let current = "alpha--2026-12-09-1200-UTC.zip";
        let old = "alpha--2026-12-08-1200-UTC.zip";
        let keys = [
            current,
            old,
            "beta--2026-12-09-1200-UTC.zip",
            "beta--2026-12-08-1200-UTC.zip",
            "alpha__old-project--2026-12-08-1200-UTC.zip",
            "alpha__old-project--2026-12-07-1200-UTC.zip",
            "alpha__db--2026-12-09-1200-UTC.dump",
            "alpha__db--2026-12-08-1200-UTC.dump",
        ];
        assert_eq!(
            retention_candidates(&config(), objects(&keys), current),
            vec![old]
        );
    }

    #[test]
    fn streamed_retention_keeps_different_extensions_separate() {
        let current = "alpha__db--2026-12-09-1200-UTC.dump";
        let old = "alpha__db--2026-12-08-1200-UTC.dump";
        let keys = [
            current,
            old,
            "alpha__db--2026-12-10-1200-UTC.tar",
            "alpha__db--2026-12-07-1200-UTC.tar",
        ];
        assert_eq!(
            retention_candidates(&config(), objects(&keys), current),
            vec![old]
        );
    }

    #[test]
    fn retention_does_not_delete_just_uploaded_key_during_clock_skew() {
        let current = "alpha--2026-12-08-1200-UTC.zip";
        let newer = "alpha--2026-12-09-1200-UTC.zip";
        assert!(retention_candidates(&config(), objects(&[current, newer]), current).is_empty());
    }

    #[test]
    fn incomplete_listing_cannot_authorize_pruning() {
        let current = "alpha--2026-12-10-1200-UTC.zip";
        assert!(retention_candidates(
            &config(),
            objects(&[
                "alpha--2026-12-09-1200-UTC.zip",
                "alpha--2026-12-08-1200-UTC.zip"
            ]),
            current
        )
        .is_empty());
    }

    #[test]
    fn malformed_timestamp_is_not_a_retention_candidate() {
        let current = "alpha--2026-12-09-1200-UTC.zip";
        assert!(retention_candidates(
            &config(),
            objects(&[current, "alpha--uncertain.zip"]),
            current
        )
        .is_empty());
    }

    #[test]
    fn zero_keep_is_fail_closed() {
        let mut cfg = config();
        cfg.retention_keep = 0;
        let current = "alpha--2026-12-09-1200-UTC.zip";
        assert!(retention_candidates(
            &cfg,
            objects(&[current, "alpha--2026-12-08-1200-UTC.zip"]),
            current
        )
        .is_empty());
    }

    #[test]
    fn utc_new_format_orders_by_actual_time_and_applies_override_to_decoded_chain() {
        let mut cfg = config();
        cfg.retention_keep_overrides
            .insert("daily archive".to_string(), 2);
        let current="alpha__~6461696c792061726368697665--2026-12-09-120000-000000000-UTC-00000000000000000000000000000003.dump";
        let mid="alpha__~6461696c792061726368697665--2026-12-09-115959-999999999-UTC-00000000000000000000000000000002.dump";
        let old="alpha__~6461696c792061726368697665--2026-12-09-115959-000000000-UTC-00000000000000000000000000000001.dump";
        assert_eq!(
            retention_candidates(&cfg, objects(&[old, current, mid, current]), current),
            vec![old]
        );
    }

    #[test]
    fn ambiguous_legacy_aliases_are_preserved_across_migration() {
        let current="alpha__dropcat-db--2026-12-09-120000-000000000-UTC-00000000000000000000000000000003.dump";
        let old = "alpha__dropcat-db--2026-12-08-1200-UTC.dump";
        let prev="alpha__dropcat-db--2026-12-08-120000-000000000-UTC-00000000000000000000000000000002.dump";
        assert_eq!(
            retention_candidates(&config(), objects(&[current, old, prev]), current),
            vec![prev]
        );
    }

    #[test]
    fn exact_unambiguous_legacy_history_can_still_be_pruned() {
        let current = "alpha--2026-12-09-120000-000000000-UTC-00000000000000000000000000000003.zip";
        let old = "alpha--2026-12-09-1159-UTC.zip";
        assert_eq!(
            retention_candidates(&config(), objects(&[old, current]), current),
            vec![old]
        );
    }
}

#[cfg(test)]
mod strict_run_tests {
    use super::*;
    #[test]
    fn strict_cli_flag_is_explicit_and_opt_in() {
        let strict = Cli::try_parse_from(["backup-system", "run", "--strict"]).unwrap();
        let standard = Cli::try_parse_from(["backup-system", "run"]).unwrap();
        assert!(matches!(strict.command, Command::Run { strict: true, .. }));
        assert!(matches!(
            standard.command,
            Command::Run { strict: false, .. }
        ));
    }
    #[tokio::test]
    async fn failed_strict_capture_never_reaches_storage_or_retention() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = crate::naming::unique_token().unwrap();
        let missing = std::env::temp_dir().join(format!("nyades-known-missing-{id}"));
        let cfg = Config {
            backup_root: std::env::temp_dir(),
            download_dir: std::env::temp_dir(),
            server_name: format!("strictfixture{id}"),
            timezone: chrono_tz::UTC,
            s3_endpoint: format!("http://{}", listener.local_addr().unwrap()),
            s3_region: "auto".into(),
            s3_bucket: "fixture".into(),
            s3_access_key: "fixture".into(),
            s3_secret_key: "fixture".into(),
            s3_path_style: true,
            max_file_size_mb: 10,
            max_dir_file_count: 2000,
            retention_keep: 1,
            retention_keep_overrides: Default::default(),
            telegram_bot_token: None,
            telegram_chat_id: None,
        };
        let snap = snapshot::Snapshot {
            files: vec![project::PlannedFile {
                absolute: missing,
                relative: "planned.txt".into(),
                size: 3,
            }],
            entries: Default::default(),
            total_size: 3,
        };
        // Fail-safe synthetic listener: no request may be made. Timeout also catches accidental upload attempts.
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_snapshot(&cfg, &snap, false, archive::ArchivePolicy::Strict),
        )
        .await;
        let response = listener.accept();
        let leaked: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&cfg.server_name)
            })
            .collect();
        // Clean only a uniquely named synthetic archive if the old implementation created it.
        for e in &leaked {
            if e.path().is_file() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        assert!(
            matches!(outcome, Ok(Err(_))),
            "strict capture must fail before storage"
        );
        assert!(
            matches!(response,Err(ref e) if e.kind()==std::io::ErrorKind::WouldBlock),
            "a strict capture failure contacted the fixture storage"
        );
        assert!(leaked.is_empty(), "incomplete fixture archive published");
    }
}
