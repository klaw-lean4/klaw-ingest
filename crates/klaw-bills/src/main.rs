use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use klaw_bills::auth::AssemblyApiKey;
use klaw_bills::client::{
    parse_open_assembly_response, BillQuery, BillSource, OpenAssemblyClient,
};
use klaw_bills::patcher::{build_all_legislative_patches, write_bill_patch_jsonl};
use klaw_spec::{CalendarDate, Conservation, CorpusKind, DocUid};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "klaw-bills",
    about = "Open Assembly bill collector and klaw.spec.v1.bill_patch emitter"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Fetch bill summaries from Open Assembly OpenAPI (nzmimeepazxkubdpn).
    /// Key is loaded from KLAW_ASSEMBLY_KEY env var or --key-file / KLAW_ASSEMBLY_KEY_FILE.
    Fetch {
        #[arg(long, default_value = "22")]
        age: String,
        #[arg(long, default_value_t = 1)]
        page_index: u32,
        #[arg(long, default_value_t = 20)]
        page_size: u32,
        #[arg(long)]
        bill_no: Option<String>,
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Parse a local Open Assembly JSON fixture or bill text fixture offline.
    ParseFixture {
        /// Path to an Open Assembly JSON fixture file.
        #[arg(long)]
        openapi_json: Option<PathBuf>,
        /// Path to a bill text fixture file to convert into klaw.spec.v1.bill_patch JSONL.
        #[arg(long)]
        bill_text: Option<PathBuf>,
        #[arg(long, default_value = "예시법률 일부개정법률안")]
        bill_name: String,
        #[arg(long, default_value = "000000")]
        doc_raw_id: String,
        #[arg(long, default_value = "000000")]
        doc_mst: String,
        #[arg(long, default_value = "2026-01-01")]
        eff_date: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn write_output(out: Option<PathBuf>, bytes: &[u8]) -> Result<()> {
    match out {
        Some(path) => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(&path, bytes)
                .with_context(|| format!("failed to write output to {}", path.display()))?;
        }
        None => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(bytes)?;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Fetch {
            age,
            page_index,
            page_size,
            bill_no,
            key_file,
            out,
        } => {
            let key = AssemblyApiKey::load(key_file.as_deref())?;
            let client = OpenAssemblyClient::new(key)?;
            let mut query = BillQuery::new(age, page_index, page_size);
            if let Some(no) = bill_no {
                query = query.with_bill_no(no);
            }
            let page = client.fetch_bills(&query)?;
            let mut json = serde_json::to_vec_pretty(&page)?;
            json.push(b'\n');
            write_output(out, &json)?;
        }
        Commands::ParseFixture {
            openapi_json,
            bill_text,
            bill_name,
            doc_raw_id,
            doc_mst,
            eff_date,
            out,
        } => {
            if let Some(json_path) = openapi_json {
                let bytes = fs::read(&json_path)
                    .with_context(|| format!("failed to read {}", json_path.display()))?;
                let page = parse_open_assembly_response(
                    &bytes,
                    format!("fixture://{}", json_path.display()),
                )?;
                let mut rendered = serde_json::to_vec_pretty(&page)?;
                rendered.push(b'\n');
                write_output(out, &rendered)?;
            } else if let Some(text_path) = bill_text {
                let body = fs::read_to_string(&text_path)
                    .with_context(|| format!("failed to read {}", text_path.display()))?;
                let date = CalendarDate::parse(&eff_date)
                    .map_err(|e| anyhow::anyhow!("invalid --eff-date: {e}"))?;
                let doc = DocUid {
                    corpus: CorpusKind::Law,
                    raw_id: doc_raw_id,
                    mst: doc_mst,
                    eff_date: date,
                };
                let patches = build_all_legislative_patches(doc, &bill_name, &body, date);
                // Conservation counts input units (one bill text), not patches.
                let count = 1u64;
                let mut buf = Vec::new();
                write_bill_patch_jsonl(
                    &mut buf,
                    &patches,
                    Conservation {
                        input: count,
                        ok: count,
                        failed: 0,
                        skipped: 0,
                    },
                )?;
                write_output(out, &buf)?;
            } else {
                anyhow::bail!("provide either --openapi-json <PATH> or --bill-text <PATH>");
            }
        }
    }
    Ok(())
}
