mod archive;
mod config;
mod naming;
mod project;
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
    Get { key: String },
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

async fn run_backup(cfg: &Config, projects: &[project::Project], dry_run: bool) -> Result<()> {
    let started = Instant::now();
    let snap = snapshot::collect(cfg, projects)?;
    if snap.files.is_empty() {
        println!("nothing to back up");
        return Ok(());
    }

    let filename = naming::archive_filename(&cfg.server_name, &[], cfg.timezone);
    let tree = snapshot::render_tree(cfg, &snap, &filename);
    let archive_path = if dry_run {
        cfg.download_dir.join(&filename)
    } else {
        std::env::temp_dir().join(&filename)
    };
    let archive_warnings = archive::write_zip(
        &snap.files,
        &[("_snapshot/TREE.txt", tree.as_bytes())],
        &archive_path,
    )?;
    let zip_size = std::fs::metadata(&archive_path)?.len();

    let skipped = snapshot::skipped_by_category(&snap);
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
        println!("dry run: kept {} locally, nothing uploaded", archive_path.display());
        return Ok(());
    }

    let bucket = storage::bucket(cfg)?;
    storage::upload_file(&bucket, &archive_path, &filename).await?;
    let _ = std::fs::remove_file(&archive_path);
    println!("uploaded {filename} in {:.1}s", started.elapsed().as_secs_f32());

    apply_retention(cfg, &bucket).await?;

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
    let key = naming::object_name(&cfg.server_name, &[name.to_string()], cfg.timezone, ext);
    let bucket = storage::bucket(cfg)?;
    let bytes = storage::upload_stream(&bucket, &mut tokio::io::stdin(), &key).await?;
    if bytes == 0 {
        storage::delete_object(&bucket, &key).await?;
        anyhow::bail!("stdin was empty; nothing kept for {key}");
    }
    // Machine-readable result for the caller (one JSON line on stdout).
    println!("{{\"key\":\"{key}\",\"bytes\":{bytes}}}");
    apply_retention(cfg, &bucket).await
}

// Plan retention separately from S3 I/O so it can be tested with local fixtures.
fn retention_candidates(cfg: &Config, objects: Vec<storage::RemoteObject>) -> Vec<String> {
    use std::collections::HashMap;

    // Match the same normalized server identifier used when writing keys.
    let server = naming::sanitize(&cfg.server_name);
    let mut by_chain: HashMap<Vec<String>, Vec<(String, String)>> = HashMap::new();
    for obj in objects {
        if let Some(parsed) = naming::parse_archive_filename(&obj.key) {
            if parsed.server != server {
                continue;
            }
            by_chain
                .entry(parsed.chain)
                .or_default()
                .push((parsed.timestamp, obj.key));
        }
    }

    let mut stale = Vec::new();
    for (chain, mut group) in by_chain {
        // Timestamp format is fixed-width; string order matches chronological order.
        group.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, stale_key) in group.into_iter().skip(cfg.keep_for(&chain)) {
            stale.push(stale_key);
        }
    }
    stale
}

async fn apply_retention(cfg: &Config, bucket: &s3::bucket::Bucket) -> Result<()> {
    let objects = storage::list_all(bucket).await?;
    for stale_key in retention_candidates(cfg, objects) {
        storage::delete_object(bucket, &stale_key).await?;
        eprintln!("removed old backup {}", stale_key);
    }
    Ok(())
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn config(server: &str) -> Config {
        Config {
            backup_root: PathBuf::new(),
            download_dir: PathBuf::new(),
            server_name: server.to_string(),
            timezone: chrono_tz::UTC,
            s3_endpoint: String::new(),
            s3_region: String::new(),
            s3_bucket: String::new(),
            s3_access_key: String::new(),
            s3_secret_key: String::new(),
            s3_path_style: true,
            max_file_size_mb: 10,
            max_dir_file_count: 2000,
            retention_keep: 1,
            retention_keep_overrides: HashMap::from([("db".to_string(), 2)]),
            telegram_bot_token: None,
            telegram_chat_id: None,
        }
    }

    fn objects(keys: &[&str]) -> Vec<storage::RemoteObject> {
        keys.iter()
            .map(|key| storage::RemoteObject {
                key: key.to_string(),
                size: 1,
            })
            .collect()
    }

    #[test]
    fn retention_only_prunes_current_server() {
        let cfg = config("server-a");
        let keys = [
            "server-a--2026-01-01-1200-UTC.zip",
            "server-a--2026-01-02-1200-UTC.zip",
            "server-b--2026-01-01-1200-UTC.zip",
            "server-b--2026-01-02-1200-UTC.zip",
            "server-a__db--2026-01-01-1200-UTC.dump",
            "server-a__db--2026-01-02-1200-UTC.dump",
            "server-a__db--2026-01-03-1200-UTC.dump",
            "unrelated.txt",
        ];
        let mut stale = retention_candidates(&cfg, objects(&keys));
        stale.sort();
        assert_eq!(stale, vec![keys[0], keys[4]]);
    }

    #[test]
    fn retention_matches_normalized_server_name() {
        let cfg = config("server a");
        let keys = [
            "server-a--2026-01-01-1200-UTC.zip",
            "server-a--2026-01-02-1200-UTC.zip",
            "server-b--2026-01-01-1200-UTC.zip",
            "server-b--2026-01-02-1200-UTC.zip",
        ];
        assert_eq!(retention_candidates(&cfg, objects(&keys)), vec![keys[0]]);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load()?;
    let projects = discover_projects(&cfg.backup_root);

    if projects.is_empty() && !matches!(cli.command, Command::Tui | Command::Put { .. } | Command::Get { .. }) {
        println!(
            "no .backup markers found under {}",
            cfg.backup_root.display()
        );
        return Ok(());
    }

    match cli.command {
        Command::Scan => print_scan(&projects),
        Command::Audit => run_audit(&cfg, &projects)?,
        Command::Run { dry_run } => run_backup(&cfg, &projects, dry_run).await?,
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