use clap::{Parser, Subcommand, ValueEnum};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

/// veil-decoy — Honeytoken generator & local/edge tracker
///
/// Generate realistic-looking fake credentials and monitor them via either the
/// Veil edge server or a local zero-dependency loopback HTTP trap listener for
/// deterministic TTD (time-to-detection) primary evidence.
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate a new honeytoken
    Generate {
        /// Type of credential to spoof
        #[arg(value_enum)]
        kind: TokenKind,

        /// Human-readable label for this trap (used in alert messages)
        #[arg(short, long)]
        name: String,

        /// Veil edge endpoint to register the token with (optional)
        #[arg(short, long, env = "VEIL_EDGE_URL")]
        edge_url: Option<String>,
    },

    /// List all tokens registered with the edge (requires VEIL_EDGE_URL)
    List {
        #[arg(short, long, env = "VEIL_EDGE_URL")]
        edge_url: String,
    },

    /// Run a local loopback HTTP honeytoken trap and record quantitative TTD evidence JSON
    Listen {
        /// Loopback bind address (must be loopback; e.g. 127.0.0.1:0)
        #[arg(long, default_value = "127.0.0.1:0")]
        bind: String,

        /// Human-readable label for this honeytoken placement
        #[arg(short, long, default_value = "local-trap")]
        name: String,

        /// Stop after receiving this many trigger hits
        #[arg(long, default_value_t = 1)]
        max_hits: usize,

        /// Maximum wait duration in seconds before exiting cleanly
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,

        /// Optional file path where the armed trap descriptor JSON is written once listening
        #[arg(long)]
        ready_file: Option<PathBuf>,

        /// Optional file path where quantitative detection evidence JSON is written
        #[arg(long)]
        evidence_out: Option<PathBuf>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum TokenKind {
    /// AWS access key pair (AKIA…)
    Aws,
    /// Redis connection string
    Redis,
    /// Generic API key / Bearer token
    Api,
    /// PostgreSQL DSN
    Postgres,
    /// Slack bot token
    Slack,
}

// ---------------------------------------------------------------------------
// Token generation
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct Honeytoken {
    id: String,
    name: String,
    kind: String,
    value: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArmedTrap {
    schema_version: u32,
    tool: String,
    token_id: String,
    name: String,
    api_key: String,
    trap_url: String,
    bind_addr: String,
    armed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrapHit {
    hit_index: usize,
    detected_at: String,
    armed_to_trigger_ms: u64,
    post_accept_processing_us: u64,
    post_accept_processing_ms: f64,
    ttd_us: u64,
    ttd_ms: f64,
    remote_addr: String,
    method: String,
    path: String,
    user_agent: String,
    token_matched: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalTrapEvidence {
    schema_version: u32,
    tool: String,
    mode: String,
    latency_scope: String,
    trap: ArmedTrap,
    triggered: bool,
    hit_count: usize,
    matched_hit_count: usize,
    first_ttd_ms: Option<f64>,
    hits: Vec<TrapHit>,
    elapsed_ms: u64,
}

fn generate_token(kind: TokenKind, name: &str) -> Honeytoken {
    let id = Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let value = match kind {
        TokenKind::Aws => generate_aws_keypair(),
        TokenKind::Redis => generate_redis_url(),
        TokenKind::Api => generate_api_key(),
        TokenKind::Postgres => generate_postgres_dsn(),
        TokenKind::Slack => generate_slack_token(),
    };
    Honeytoken {
        id,
        name: name.to_string(),
        kind: format!("{:?}", kind).to_lowercase(),
        value,
        created_at: now,
    }
}

fn random_alphanum(len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

fn generate_aws_keypair() -> String {
    let key_id = format!("AKIA{}", random_alphanum(16).to_uppercase());
    let secret = random_alphanum(40);
    format!("AWS_ACCESS_KEY_ID={key_id}\nAWS_SECRET_ACCESS_KEY={secret}")
}

fn generate_redis_url() -> String {
    let pass = random_alphanum(24);
    format!("redis://admin:{pass}@trap.veil-edge.workers.dev:6379/0")
}

fn generate_api_key() -> String {
    format!("veil_{}", random_alphanum(40).to_lowercase())
}

fn generate_postgres_dsn() -> String {
    let pass = random_alphanum(24);
    format!("postgresql://postgres:{pass}@trap.veil-edge.workers.dev:5432/production")
}

fn generate_slack_token() -> String {
    format!(
        "xoxb-{}-{}-{}",
        random_alphanum(10),
        random_alphanum(10),
        random_alphanum(24)
    )
}

fn run_local_listener(
    bind: &str,
    name: &str,
    max_hits: usize,
    timeout_secs: u64,
    ready_file: Option<&PathBuf>,
    evidence_out: Option<&PathBuf>,
) -> Result<LocalTrapEvidence, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(bind)?;
    let local_addr = listener.local_addr()?;
    if !local_addr.ip().is_loopback() {
        return Err("veil-decoy listen refuses non-loopback bind address".into());
    }
    listener.set_nonblocking(true)?;

    let token_id = Uuid::new_v4().to_string();
    let api_key = format!("veil_decoy_{}", token_id.replace('-', ""));
    let trap_url = format!("http://{local_addr}/trap/{token_id}");
    let armed = ArmedTrap {
        schema_version: 1,
        tool: "veil-decoy".to_string(),
        token_id: token_id.clone(),
        name: name.to_string(),
        api_key: api_key.clone(),
        trap_url,
        bind_addr: local_addr.to_string(),
        armed_at: chrono::Utc::now().to_rfc3339(),
    };

    let armed_json = serde_json::to_string_pretty(&armed)?;
    if let Some(rf) = ready_file {
        if let Some(parent) = rf.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = rf.with_extension("tmp");
        fs::write(&tmp, format!("{armed_json}\n"))?;
        fs::rename(&tmp, rf)?;
    } else {
        eprintln!("{armed_json}");
    }

    let armed_instant = Instant::now();
    let deadline = armed_instant + Duration::from_secs(timeout_secs.max(1));
    let mut hits = Vec::new();
    let mut matched_hits = 0usize;
    let target_hits = max_hits.max(1);

    while matched_hits < target_hits && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                let recv_start = Instant::now();
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(2))));
                let mut req_buf = Vec::with_capacity(4096);
                let mut chunk = [0u8; 1024];
                while req_buf.len() < 16_384 && Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(rem.min(Duration::from_secs(2))));
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&chunk[..n]);
                            if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req_text = String::from_utf8_lossy(&req_buf).into_owned();
                let first_line = req_text.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("UNKNOWN").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut user_agent = String::new();
                for line in req_text.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("user-agent") {
                            user_agent = v.trim().to_string();
                        }
                    }
                }
                let token_matched = path.contains(&token_id) || req_text.contains(&api_key);
                if token_matched {
                    matched_hits += 1;
                }
                let ttd_us = recv_start.elapsed().as_micros() as u64;
                let ttd_ms = (ttd_us as f64) / 1000.0;
                hits.push(TrapHit {
                    hit_index: hits.len() + 1,
                    detected_at: chrono::Utc::now().to_rfc3339(),
                    armed_to_trigger_ms: armed_instant.elapsed().as_millis() as u64,
                    post_accept_processing_us: ttd_us,
                    post_accept_processing_ms: ttd_ms,
                    ttd_us,
                    ttd_ms,
                    remote_addr: peer.to_string(),
                    method,
                    path,
                    user_agent,
                    token_matched,
                });

                let body = r#"{"error":"invalid_api_key","status":"unauthorized"}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }

    let matched_hit_count = hits.iter().filter(|h| h.token_matched).count();
    let first_ttd_ms = hits.iter().find(|h| h.token_matched).map(|h| h.ttd_ms);
    let evidence = LocalTrapEvidence {
        schema_version: 1,
        tool: "veil-decoy".to_string(),
        mode: "local-listen".to_string(),
        latency_scope: "post_accept_processing".to_string(),
        trap: armed,
        triggered: matched_hit_count > 0,
        hit_count: hits.len(),
        matched_hit_count,
        first_ttd_ms,
        hits,
        elapsed_ms: armed_instant.elapsed().as_millis() as u64,
    };

    let ev_json = serde_json::to_string_pretty(&evidence)?;
    if let Some(out) = evidence_out {
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(out, format!("{ev_json}\n"))?;
    }
    println!("{ev_json}");
    Ok(evidence)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::Generate {
            kind,
            name,
            edge_url,
        } => {
            let token = generate_token(kind, &name);

            println!("\n🎯  Honeytoken generated\n");
            println!("  ID      : {}", token.id);
            println!("  Name    : {}", token.name);
            println!("  Kind    : {}", token.kind);
            println!("  Created : {}", token.created_at);
            println!("\n━━━  Embed the following into your target file  ━━━\n");
            println!("{}", token.value);
            println!("\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━\n");

            if let Some(url) = edge_url {
                match register_with_edge(&url, &token) {
                    Ok(_) => println!("✅  Registered with edge server — monitoring active."),
                    Err(e) => eprintln!("⚠️   Edge registration failed: {e}"),
                }
            } else {
                println!("💡  Tip: set VEIL_EDGE_URL to auto-register with the edge tracker.");
            }
        }

        Commands::List { edge_url } => {
            println!("📋  Fetching registered tokens from {edge_url} …");
            println!("(not yet implemented — coming in v0.2)");
        }

        Commands::Listen {
            bind,
            name,
            max_hits,
            timeout_secs,
            ready_file,
            evidence_out,
        } => {
            if let Err(e) = run_local_listener(
                &bind,
                &name,
                max_hits,
                timeout_secs,
                ready_file.as_ref(),
                evidence_out.as_ref(),
            ) {
                eprintln!("veil-decoy listen error: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn register_with_edge(
    base_url: &str,
    token: &Honeytoken,
) -> Result<(), Box<dyn std::error::Error>> {
    let url = format!("{}/register", base_url.trim_end_matches('/'));
    let client = reqwest::blocking::Client::new();
    let res = client.post(&url).json(token).send()?;
    if res.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", res.status()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn local_listener_detects_honeytoken_trigger_and_emits_ttd_evidence() {
        let dir = std::env::temp_dir().join(format!("veil-decoy-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("ready.json");
        let ev_out = dir.join("evidence.json");
        let ready_bg = ready.clone();

        let client_handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let armed: ArmedTrap = loop {
                if let Ok(raw) = fs::read_to_string(&ready_bg) {
                    if let Ok(parsed) = serde_json::from_str::<ArmedTrap>(&raw) {
                        break parsed;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for ready file"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            let mut stream = TcpStream::connect(&armed.bind_addr).unwrap();
            let req = format!(
                "GET /trap/{} HTTP/1.1\r\nHost: {}\r\nUser-Agent: synth-attacker/1.0\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                armed.token_id, armed.bind_addr, armed.api_key
            );
            stream.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            let _ = stream.read_to_string(&mut resp);
            assert!(resp.starts_with("HTTP/1.1 401"));
        });

        let ev = run_local_listener(
            "127.0.0.1:0",
            "ci-secret-trap",
            1,
            5,
            Some(&ready),
            Some(&ev_out),
        )
        .unwrap();
        client_handle.join().unwrap();

        assert!(ev.triggered);
        assert_eq!(ev.hit_count, 1);
        assert_eq!(ev.matched_hit_count, 1);
        assert!(ev.first_ttd_ms.is_some());
        assert_eq!(ev.hits[0].user_agent, "synth-attacker/1.0");
        assert!(ev_out.is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
