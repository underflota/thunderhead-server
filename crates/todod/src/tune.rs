//! `todod tune`: pick the best model this machine can run well.
//!
//! 1. Detect the hardware: RAM, CPU, and a GPU (NVIDIA via `nvidia-smi`, or
//!    Apple Silicon's unified memory).
//! 2. Filter a ladder of models, best first, by what fits in memory.
//! 3. With `--apply`: download each candidate in turn (asking first), run a
//!    few real requests through the agent against a scratch database, and
//!    keep the first that is accurate and fast enough. The choice goes in
//!    `todo.local.toml` (machine-specific, not committed), which every
//!    program reads on top of `todo.toml`.
//!
//! Memory says what *can* run; only the benchmark says what runs *well*:
//! CPU speed, memory bandwidth and Ollama's GPU support vary too much to
//! predict. Only non-thinking (instruct) models are candidates: thinking
//! models spend tens of seconds reasoning before every tool call.

use std::io::{IsTerminal, Write};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use thunderhead::category::Category;
use thunderhead::clock;
use thunderhead::db::Db;
use thunderhead::timeparse::{self, FORMAT};

use crate::agent::{Agent, Question, Reply};
use crate::config::{Config, LlmConfig};
use crate::ollama::Ollama;
use crate::tools::ToolServer;

const USAGE: &str = "usage: todod tune [--apply | --list] [OPTIONS]

Detects this machine's hardware and picks the best model it can run well.
Without --apply it only shows the plan.

  --apply           download candidates (asking first), test them, and write
                    the winner to todo.local.toml
  --no-test         with --apply: use the best fit (or --model) untested
  --list            only list which models fit; with --ram and --vram or
                    --cpu-only, for some other machine (scripts/deploy.sh)
  --yes             don't ask before downloading
  --max-seconds N   slowest acceptable typical request (default 15)
  --model TAG       test just this Ollama model instead of the ladder
  --ram GB          pretend the machine has this much RAM
  --vram GB         pretend it has an NVIDIA GPU with this much memory
  --cpu-only        ignore any GPU
  --disk GB         pretend this much disk is free for models
  --config PATH     config file (default: ./todo.toml)
  -v                show each test request's reply

Stop todod first (scripts/todo-agent tune does this for you): the test
loads models into the same Ollama.";

/// A model on the ladder.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub tag: &'static str,
    pub name: &'static str,
    /// Download size (≈ weights in memory), GB.
    pub size_gb: f64,
    /// Sensible without a GPU. A big dense-ish model on a CPU takes minutes
    /// per request however much RAM there is.
    pub cpu_ok: bool,
}

/// Best first. All are Qwen3 2507 *instruct* (non-thinking) models, the
/// family the prompt and guardrails were tuned on. 30B-A3B is a
/// mixture-of-experts model that runs only ~3B parameters per token: far
/// smarter than the 4B and nearly as fast, which makes it the step up for a
/// big-RAM machine with no GPU.
pub const LADDER: &[Candidate] = &[
    Candidate {
        tag: "qwen3:235b-instruct",
        name: "Qwen3 235B-A22B Instruct (q4)",
        size_gb: 142.2,
        cpu_ok: false,
    },
    Candidate {
        tag: "qwen3:30b-a3b-instruct-2507-q8_0",
        name: "Qwen3 30B-A3B Instruct (q8)",
        size_gb: 32.5,
        cpu_ok: true,
    },
    Candidate {
        tag: "qwen3:30b-instruct",
        name: "Qwen3 30B-A3B Instruct (q4)",
        size_gb: 18.6,
        cpu_ok: true,
    },
    Candidate {
        tag: "qwen3:4b-instruct-2507-q8_0",
        name: "Qwen3 4B Instruct (q8)",
        size_gb: 4.3,
        cpu_ok: true,
    },
    Candidate {
        tag: "qwen3:4b-instruct",
        name: "Qwen3 4B Instruct (q4)",
        size_gb: 2.5,
        cpu_ok: true,
    },
];

/// Memory a model needs: weights, plus the KV cache for a 4K context and
/// runtime overhead.
pub fn need_gb(c: &Candidate) -> f64 {
    c.size_gb * 1.05 + 1.5
}

/// RAM and GPU memory are counted in GiB, the unit behind "8 GB" on a spec
/// sheet; model sizes are Ollama's (decimal) GB, which errs on the safe side.
const GIB: f64 = 1_073_741_824.0;

#[derive(Debug, Clone, PartialEq)]
pub enum Gpu {
    None,
    /// Apple Silicon: the GPU shares system RAM.
    Apple,
    Nvidia {
        name: String,
        count: usize,
        vram_gb: f64,
    },
}

#[derive(Debug, Clone)]
pub struct Hardware {
    pub os: String,
    pub cpu: String,
    pub cores: usize,
    pub ram_gb: f64,
    pub gpu: Gpu,
}

impl Hardware {
    pub fn detect() -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        if cfg!(target_os = "macos") {
            let memsize = sysctl("hw.memsize").context("reading RAM size (sysctl hw.memsize)")?;
            let ram: f64 = memsize.parse().context("parsing hw.memsize")?;
            return Ok(Hardware {
                os: "macOS".into(),
                cpu: sysctl("machdep.cpu.brand_string").unwrap_or_else(|_| "unknown CPU".into()),
                cores,
                ram_gb: ram / GIB,
                gpu: if cfg!(target_arch = "aarch64") {
                    Gpu::Apple
                } else {
                    Gpu::None // Intel Macs: Ollama runs on the CPU
                },
            });
        }
        let meminfo = std::fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let gpu = Command::new("nvidia-smi")
            .args([
                "--query-gpu=name,memory.total",
                "--format=csv,noheader,nounits",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_nvidia_smi(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(Gpu::None);
        Ok(Hardware {
            os: std::env::consts::OS.into(),
            cpu: cpuinfo
                .lines()
                .find_map(|l| l.strip_prefix("model name"))
                .and_then(|l| l.split_once(':'))
                .map_or("unknown CPU".into(), |(_, v)| v.trim().to_string()),
            cores,
            ram_gb: parse_meminfo(&meminfo)
                .ok_or_else(|| anyhow!("no MemTotal in /proc/meminfo"))?,
            gpu,
        })
    }

    pub fn summary(&self) -> String {
        let gpu = match &self.gpu {
            Gpu::None => "no GPU (CPU only)".to_string(),
            Gpu::Apple => "Apple GPU (shares RAM)".to_string(),
            Gpu::Nvidia {
                name,
                count,
                vram_gb,
            } => {
                let n = if *count > 1 {
                    format!("{count} × ")
                } else {
                    String::new()
                };
                format!("{n}{name}, {vram_gb:.0} GB GPU memory")
            }
        };
        format!(
            "{}, {} ({} cores), {:.0} GB RAM, {gpu}",
            self.os, self.cpu, self.cores, self.ram_gb
        )
    }

    /// Memory a model may use in system RAM, leaving room for the OS, todod
    /// and whatever else the machine does.
    fn ram_budget(&self) -> f64 {
        (self.ram_gb - 3.0).min(self.ram_gb * 0.8)
    }
}

/// Where a model would run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placement {
    /// Entirely in GPU memory: fastest.
    Gpu,
    /// Apple Silicon: GPU and CPU share RAM.
    Unified,
    /// Split between GPU and system RAM (Ollama does this automatically).
    Split,
    Cpu,
}

impl Placement {
    fn label(self) -> &'static str {
        match self {
            Placement::Gpu => "on the GPU",
            Placement::Unified => "on the Apple GPU",
            Placement::Split => "split between GPU and CPU",
            Placement::Cpu => "on the CPU",
        }
    }
}

/// Where `c` would run on `hw`, or why it doesn't fit.
pub fn place(hw: &Hardware, c: &Candidate) -> Result<Placement, String> {
    let need = need_gb(c);
    let ram = hw.ram_budget();
    match &hw.gpu {
        Gpu::Apple => {
            // macOS lets the GPU use about 2/3 of RAM (3/4 on big machines).
            let share = if hw.ram_gb > 64.0 { 0.75 } else { 0.67 };
            let budget = hw.ram_gb * share;
            if need <= budget {
                Ok(Placement::Unified)
            } else {
                Err(format!(
                    "needs {need:.1} GB, the GPU can use {budget:.1} GB"
                ))
            }
        }
        Gpu::Nvidia { vram_gb, .. } => {
            if need <= vram_gb - 0.5 {
                Ok(Placement::Gpu)
            } else if c.cpu_ok && need <= ram {
                Ok(Placement::Split)
            } else if !c.cpu_ok {
                Err(format!(
                    "needs {need:.1} GB of GPU memory, there is {vram_gb:.1} GB"
                ))
            } else {
                Err(format!("needs {need:.1} GB, {ram:.1} GB available"))
            }
        }
        Gpu::None => {
            if !c.cpu_ok {
                Err("too slow without a GPU".into())
            } else if need <= ram {
                Ok(Placement::Cpu)
            } else {
                Err(format!("needs {need:.1} GB, {ram:.1} GB available"))
            }
        }
    }
}

/// The ladder models that fit, best first. If none do (a very small
/// machine), the smallest, which is the best there is.
pub fn plan(hw: &Hardware) -> Vec<(Candidate, Placement)> {
    let fits: Vec<(Candidate, Placement)> = LADDER
        .iter()
        .filter_map(|c| place(hw, c).ok().map(|p| (c.clone(), p)))
        .collect();
    if fits.is_empty() {
        let smallest = LADDER.last().unwrap().clone();
        return vec![(smallest, Placement::Cpu)];
    }
    fits
}

fn sysctl(name: &str) -> Result<String> {
    let out = Command::new("sysctl").args(["-n", name]).output()?;
    anyhow::ensure!(out.status.success(), "sysctl {name} failed");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// "MemTotal:       65843296 kB" → GB.
fn parse_meminfo(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024.0 / GIB)
}

/// `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits`:
/// one "NVIDIA GeForce RTX 4090, 24564" line (MiB) per GPU. Ollama spreads a
/// model over several GPUs, so their memory adds up.
fn parse_nvidia_smi(text: &str) -> Option<Gpu> {
    let gpus: Vec<(String, f64)> = text
        .lines()
        .filter_map(|l| {
            let (name, mib) = l.rsplit_once(',')?;
            Some((name.trim().to_string(), mib.trim().parse::<f64>().ok()?))
        })
        .collect();
    let (name, _) = gpus.first()?;
    Some(Gpu::Nvidia {
        name: name.clone(),
        count: gpus.len(),
        vram_gb: gpus.iter().map(|(_, m)| m * 1_048_576.0 / GIB).sum(),
    })
}

/// Free space where Ollama keeps models, in GB, if it can be found.
fn free_disk_gb() -> Option<f64> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = [
        std::env::var("OLLAMA_MODELS").unwrap_or_default(),
        format!("{home}/.ollama/models"),
        "/usr/share/ollama/.ollama/models".into(), // the Linux service's default
        home,
    ]
    .into_iter()
    .find(|d| !d.is_empty() && std::path::Path::new(d).exists())?;
    let out = Command::new("df").args(["-Pk", &dir]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let kb: f64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(kb * 1024.0 / 1e9)
}

/// Whether downloading `c` would (nearly) fill the disk.
fn disk_too_small(c: &Candidate, free_gb: Option<f64>) -> bool {
    free_gb.is_some_and(|free| c.size_gb > 0.0 && free < c.size_gb + 2.0)
}

/// Prints the ladder with what fits on `hw`, then the best fit.
fn print_ladder(hw: &Hardware, free_gb: Option<f64>) {
    println!("Models, best first:");
    for c in LADDER {
        let fit = match place(hw, c) {
            Ok(_) if disk_too_small(c, free_gb) => format!(
                "fits in memory, but only {:.1} GB of disk is free",
                free_gb.unwrap_or_default()
            ),
            Ok(p) => format!("fits, would run {}", p.label()),
            Err(why) => format!("no: {why}"),
        };
        println!("  {:<34} {:>6.1} GB  {fit}", c.tag, c.size_gb);
    }
    match plan(hw).iter().find(|(c, _)| !disk_too_small(c, free_gb)) {
        Some((c, _)) => println!("\nBest fit: {} ({})", c.tag, c.name),
        None => println!("\nBest fit: none (not enough free disk)"),
    }
}

struct Opts {
    config: Option<String>,
    apply: bool,
    no_test: bool,
    list: bool,
    yes: bool,
    max_seconds: f64,
    model: Option<String>,
    ram: Option<f64>,
    vram: Option<f64>,
    cpu_only: bool,
    disk: Option<f64>,
    verbose: bool,
}

fn parse_opts(args: impl Iterator<Item = String>) -> Result<Option<Opts>> {
    let mut o = Opts {
        config: None,
        apply: false,
        no_test: false,
        list: false,
        yes: false,
        max_seconds: 15.0,
        model: None,
        ram: None,
        vram: None,
        cpu_only: false,
        disk: None,
        verbose: false,
    };
    let mut args = args;
    fn value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
        args.next()
            .ok_or_else(|| anyhow!("{flag} needs a value\n\n{USAGE}"))
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--apply" => o.apply = true,
            "--no-test" => o.no_test = true,
            "--list" => o.list = true,
            "--yes" | "-y" => o.yes = true,
            "--cpu-only" => o.cpu_only = true,
            "-v" | "--verbose" => o.verbose = true,
            "--config" => o.config = Some(value(&mut args, &arg)?),
            "--model" => o.model = Some(value(&mut args, &arg)?),
            "--max-seconds" => o.max_seconds = value(&mut args, &arg)?.parse()?,
            "--ram" => o.ram = Some(value(&mut args, &arg)?.parse()?),
            "--vram" => o.vram = Some(value(&mut args, &arg)?.parse()?),
            "--disk" => o.disk = Some(value(&mut args, &arg)?.parse()?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(None);
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(Some(o))
}

pub fn main(args: impl Iterator<Item = String>) -> Result<()> {
    let Some(opts) = parse_opts(args)? else {
        return Ok(());
    };

    let mut hw = Hardware::detect()?;
    if let Some(ram) = opts.ram {
        hw.ram_gb = ram;
    }
    if let Some(vram) = opts.vram {
        hw.gpu = Gpu::Nvidia {
            name: "GPU (--vram)".into(),
            count: 1,
            vram_gb: vram,
        };
    }
    if opts.cpu_only {
        hw.gpu = Gpu::None;
    }
    let free_gb = opts.disk.or_else(free_disk_gb);
    if opts.list {
        print_ladder(&hw, free_gb);
        return Ok(());
    }

    let (config, source): (Config, _) = thunderhead::config::load(opts.config.as_deref())?;
    clock::set_zone(&config.time.zone)?;
    println!("This machine: {}", hw.summary());
    println!("Current model: {} (from {source})\n", config.llm.model);

    let candidates: Vec<(Candidate, Option<Placement>)> = match &opts.model {
        Some(tag) => vec![(
            LADDER
                .iter()
                .find(|c| c.tag == tag.as_str())
                .cloned()
                .unwrap_or(Candidate {
                    tag: Box::leak(tag.clone().into_boxed_str()),
                    name: "(your choice)",
                    size_gb: 0.0,
                    cpu_ok: true,
                }),
            None,
        )],
        None => {
            print_ladder(&hw, free_gb);
            plan(&hw).into_iter().map(|(c, p)| (c, Some(p))).collect()
        }
    };
    if !opts.apply {
        println!(
            "\nTo download it (asking first), check it's fast and accurate enough here, and use it:\n  \
             scripts/todo-agent tune     (or: todod tune --apply)"
        );
        return Ok(());
    }

    if !config.llm.is_on() {
        bail!("[llm] url is empty, so there is no model to choose");
    }
    let ollama = Ollama::new(LlmConfig {
        timeout_secs: config.llm.timeout_secs.max(600), // a cold 30B load is slow
        ..config.llm.clone()
    });
    let installed = ollama
        .installed()
        .context("Ollama isn't running (start it, then try again)")?;
    // Benchmarks need the memory: unload whatever is loaded (todod's model
    // included, which is why todod should be stopped).
    let loaded = if opts.no_test {
        Vec::new()
    } else {
        ollama.loaded()?
    };
    for m in loaded {
        println!("Unloading {m} from Ollama to free memory");
        ollama.unload(&m)?;
    }

    let mut downloaded = Vec::new();
    for (c, placement) in &candidates {
        println!();
        let have = installed.iter().any(|m| m == c.tag);
        if !have {
            // Looked up again each time: earlier downloads used some of it.
            let free_gb = opts.disk.or_else(free_disk_gb);
            if !confirm_download(c, free_gb, opts.yes)? {
                println!("Skipping {}.", c.tag);
                continue;
            }
            let status = Command::new("ollama")
                .args(["pull", c.tag])
                .status()
                .context("running `ollama pull` (is the ollama command installed?)")?;
            if !status.success() {
                println!("Download of {} failed; trying the next one.", c.tag);
                continue;
            }
            downloaded.push(c.tag);
        }
        if opts.no_test {
            let timeout = config.llm.timeout_secs;
            let path = write_local(opts.config.as_deref(), c, &hw, timeout, None)?;
            println!("Using {} (not tested). Saved to {}.", c.tag, path.display());
            return Ok(());
        }
        let where_ = placement
            .map(|p| format!(", {}", p.label()))
            .unwrap_or_default();
        println!("Testing {}{where_}...", c.tag);
        let llm = LlmConfig {
            model: c.tag.to_string(),
            ..config.llm.clone()
        };
        let result = bench(llm, &config, opts.verbose);
        let _ = ollama.unload(c.tag);
        let b = match result {
            Ok(b) => b,
            Err(e) => {
                println!("  failed: {e:#}");
                continue;
            }
        };
        println!(
            "  loaded in {:.0}s; {}/{} requests right; typical {:.1}s, slowest {:.1}s",
            b.load.as_secs_f64(),
            b.passed,
            b.total,
            b.median,
            b.slowest
        );
        for f in &b.failures {
            println!("  ✗ {f}");
        }
        println!(
            "  {}/{} types right (not counted)",
            TYPES.len() - b.wrong_types.len(),
            TYPES.len()
        );
        for w in &b.wrong_types {
            println!("  ✗ {w}");
        }
        let fast = b.median <= opts.max_seconds && b.slowest <= opts.max_seconds * 2.0;
        if b.accurate && fast {
            let timeout = config.llm.timeout_secs.max((b.slowest * 6.0).ceil() as u64);
            let path = write_local(opts.config.as_deref(), c, &hw, timeout, Some(&b))?;
            println!("\n✓ Using {}. Saved to {}.", c.tag, path.display());
            let unused: Vec<&str> = downloaded.into_iter().filter(|t| *t != c.tag).collect();
            if !unused.is_empty() {
                println!(
                    "Downloaded but not used (free the space with `ollama rm`): {}",
                    unused.join(", ")
                );
            }
            println!("Restart todod to switch (scripts/todo-agent does this for you).");
            return Ok(());
        }
        println!(
            "  ✗ not good enough here ({}); trying the next one",
            if !b.accurate {
                "wrong answers"
            } else {
                "too slow"
            }
        );
    }
    bail!(
        "no model passed. Your config is unchanged. Try --max-seconds with a higher limit, or --model TAG"
    )
}

fn confirm_download(c: &Candidate, free_gb: Option<f64>, yes: bool) -> Result<bool> {
    if disk_too_small(c, free_gb) {
        println!(
            "Not enough disk space for {} ({:.1} GB needed, {:.1} GB free).",
            c.tag,
            c.size_gb + 2.0,
            free_gb.unwrap_or_default()
        );
        return Ok(false);
    }
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "{} isn't downloaded; re-run with --yes to allow downloads",
            c.tag
        );
    }
    let size = if c.size_gb > 0.0 {
        format!(" ({:.1} GB)", c.size_gb)
    } else {
        String::new()
    };
    print!("Download {}{size} to test it? [y/N] ", c.tag);
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// The result of running the test requests.
pub struct Bench {
    pub load: Duration,
    /// Every basic request right, and at most `HARD_MISSES` hard ones wrong.
    pub accurate: bool,
    pub passed: usize,
    pub total: usize,
    pub failures: Vec<String>,
    /// Which of `TYPES` got another type, or none.
    pub wrong_types: Vec<String>,
    /// Seconds per request.
    pub median: f64,
    pub slowest: f64,
}

type Check = fn(&Db, &Reply) -> Result<(), String>;

/// Real requests, each checked by what it did to the database, so the model
/// and the guardrails are tested together, as they run. A model must get all
/// of these right.
const BASIC: &[(&str, Check)] = &[
    ("remind me tomorrow morning to call the dentist", |db, _| {
        let t = find(db, "dentist")?;
        let want = (clock::now().date() + chrono::Duration::days(1))
            .and_hms_opt(9, 0, 0)
            .unwrap()
            .format(FORMAT)
            .to_string();
        (t.due_at.as_deref() == Some(want.as_str()))
            .then_some(())
            .ok_or(format!("due {:?}, expected {want}", t.due_at))
    }),
    (
        "remind me every wednesday at 6pm to roll the trash cans down to the curb",
        |db, _| {
            let t = find(db, "trash")?;
            match t.repeat_text() {
                Some(r) if r == "every Wed at 18:00" => Ok(()),
                other => Err(format!("repeat {other:?}, expected every Wed at 18:00")),
            }
        },
    ),
    ("add buy batteries", |db, _| {
        // The default (`default_due` in todo.toml), not a time it made up.
        let t = find(db, "batter")?;
        let due = t.due_at.as_deref();
        (due.is_none_or(|d| d.ends_with(" 18:00")))
            .then_some(())
            .ok_or(format!("got a due time ({due:?}) nobody asked for"))
    }),
    ("I called the dentist", |db, _| {
        let t = find(db, "dentist")?;
        (t.status == "done")
            .then_some(())
            .ok_or("the dentist task is still open".into())
    }),
    ("skip the trash this week", |db, _| {
        let t = find(db, "trash")?;
        (db.history()
            .map_err(|e| e.to_string())?
            .get(&t.id)
            .is_some_and(|h| h.iter().any(|o| o.outcome == "skipped")))
        .then_some(())
        .ok_or("the trash wasn't skipped".into())
    }),
    ("what's on my list?", |_, reply| {
        called(reply, "list_tasks")
            .then_some(())
            .ok_or("didn't list the tasks".into())
    }),
];

/// Tasks added before `HARD`: (title, due phrase).
const HARD_TASKS: &[(&str, Option<&str>)] = &[
    ("Email Dana about the budget", Some("tomorrow 11am")),
    ("Email Dan about the invoice", Some("tomorrow 2pm")),
    ("Walk Jax", Some("today 11:59pm")),
    ("Renew the car registration", Some("tomorrow 4pm")),
    ("Pick up the dry cleaning", None),
    ("Pay the rent", Some("in 9 days")),
];

/// Looser wording, near-identical names, follow-ups and non-requests. One
/// miss is allowed (`HARD_MISSES`). Where a guardrail may ask "Did you mean
/// …?", asking about the right task counts as right.
const HARD: &[(&str, Check)] = &[
    ("sent dan the invoice", |db, _| {
        if find(db, "dana")?.status != "open" {
            return Err("completed Dana's task instead of Dan's".into());
        }
        (find(db, "invoice")?.status == "done")
            .then_some(())
            .ok_or("Dan's task is still open".into())
    }),
    ("took the dog out", |db, reply| {
        (find(db, "jax")?.status == "done" || asks_about(reply, "Jax"))
            .then_some(())
            .ok_or(format!("said {:?}", reply.text))
    }),
    ("push the car thing to next monday at 10am", |db, reply| {
        due_or_asks(db, reply, "registration", "next monday at 10am")
    }),
    (
        "text sam about the concert tickets friday at noon",
        |db, _| due_is(db, "sam", "friday at noon"),
    ),
    // Same conversation as the request before it (see `bench`).
    (FOLLOW_UP, |db, reply| {
        due_or_asks(db, reply, "sam", "friday at 3pm")
    }),
    ("what do I have on friday?", |_, reply| {
        let t = reply.text.to_lowercase();
        (called(reply, "list_tasks") && t.contains("sam") && !t.contains("dry cleaning"))
            .then_some(())
            .ok_or(format!("said {:?}", reply.text))
    }),
    ("never mind about the dry cleaning", |db, reply| {
        (find(db, "dry cleaning").is_err() || asks_about(reply, "dry cleaning"))
            .then_some(())
            .ok_or("the dry cleaning is still there".into())
    }),
    ("did I pay the rent yet?", |db, reply| {
        if find(db, "rent")?.status != "open" || changed_anything(reply) {
            return Err("took a question as an instruction".into());
        }
        (reply.text.to_lowercase().contains("rent"))
            .then_some(())
            .ok_or(format!("didn't answer: {:?}", reply.text))
    }),
    (
        "don't let me forget mom's birthday on january 5",
        |db, _| due_is(db, "birthday", "january 5"),
    ),
    ("thanks, you're the best", |_, reply| {
        (!changed_anything(reply))
            .then_some(())
            .ok_or("changed something".into())
    }),
];

/// Which type the model should give each new task: (request, word in its
/// title, type). Reported, but no reason to turn a model down: a wrong type is
/// seen in the reply and easily changed.
const TYPES: &[(&str, &str, Category)] = &[
    (
        "every month, remind me to change the furnace air filter",
        "filter",
        Category::House,
    ),
    (
        "call the dentist tomorrow at 9am",
        "dentist",
        Category::Health,
    ),
    ("dentist friday at 2pm", "dentist", Category::Events),
    (
        "I have a physical therapy appointment on the 14th at 11",
        "therapy",
        Category::Events,
    ),
    ("vet for Jax thursday 4pm", "jax", Category::Events),
    ("eye doctor wednesday at 10am", "eye", Category::Events),
    (
        "dinner with Robin saturday at 7pm",
        "robin",
        Category::Events,
    ),
    ("take my pills every day at 8am", "pills", Category::Health),
    (
        "refill my prescription tomorrow",
        "prescription",
        Category::Health,
    ),
    (
        "email Priya the quarterly report by thursday 10am",
        "priya",
        Category::Work,
    ),
    (
        "give the cat her flea drops tonight",
        "flea",
        Category::House,
    ),
    ("team meeting monday at 10am", "meeting", Category::Events),
    ("renew my passport next month", "passport", Category::Other),
];

const FOLLOW_UP: &str = "actually make it 3pm";
const HARD_MISSES: usize = 1;

fn called(reply: &Reply, tool: &str) -> bool {
    reply.calls.iter().any(|c| c.name == tool)
}

fn changed_anything(reply: &Reply) -> bool {
    reply
        .calls
        .iter()
        .any(|c| !matches!(c.name.as_str(), "list_tasks" | "get_current_datetime"))
}

fn asks_about(reply: &Reply, title: &str) -> bool {
    reply.confirm && reply.text.contains(title)
}

fn due_is(db: &Db, word: &str, phrase: &str) -> Result<(), String> {
    let t = find(db, word)?;
    let want = timeparse::resolve(phrase, clock::now())?
        .format(FORMAT)
        .to_string();
    (t.due_at.as_deref() == Some(want.as_str()))
        .then_some(())
        .ok_or(format!("due {:?}, expected {want}", t.due_at))
}

/// Moved to the right time, or asking first about the right task.
fn due_or_asks(db: &Db, reply: &Reply, word: &str, phrase: &str) -> Result<(), String> {
    if reply.confirm && reply.text.to_lowercase().contains(word) {
        return Ok(());
    }
    due_is(db, word, phrase).map_err(|e| format!("{e}; said {:?}", reply.text))
}

fn find(db: &Db, word: &str) -> Result<thunderhead::db::Task, String> {
    db.list(&Default::default())
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|t| t.title.to_lowercase().contains(word))
        .ok_or(format!("no task about {word:?} was created"))
}

/// Loads the model and runs `BASIC`, then `HARD`, then `TYPES`, against an in-memory database.
pub fn bench(llm: LlmConfig, config: &Config, verbose: bool) -> Result<Bench> {
    let started = Instant::now();
    let mut agent = Agent::new(
        Ollama::new(llm),
        ToolServer::new(Db::open(":memory:")?, &config.agent)?,
        &config.agent,
    );
    agent.warm_up()?;
    let load = started.elapsed();

    let mut session = 0;
    let mut times = Vec::new();
    let mut failures = Vec::new();
    let mut run = |agent: &mut Agent, cases: &[(&str, Check)]| -> Result<usize> {
        let mut missed = 0;
        for (text, check) in cases {
            let t = Instant::now();
            // Separate conversations, as if each were typed after a pause.
            if *text != FOLLOW_UP {
                session += 1;
            }
            let session = format!("tune{session}");
            let mut reply = agent.handle(&session, text, None)?;
            // On a Friday, "friday at noon" is asked about: take the first
            // choice, which is what the checks expect.
            if let Some(q) = reply.question.take_if(|_| !reply.confirm) {
                let first = Question::button_message(&q.id, &q.answers[0].value);
                reply = agent.handle(&session, &first, None)?;
            }
            let secs = t.elapsed().as_secs_f64();
            times.push(secs);
            if verbose {
                let said = reply.text.replace('\n', "\n    ");
                println!("  > {text}  ({secs:.1}s)\n    {said}");
            }
            if let Err(why) = check(&agent.tools.db, &reply) {
                missed += 1;
                failures.push(format!("{text:?}: {why}"));
            }
        }
        Ok(missed)
    };
    let basic_missed = run(&mut agent, BASIC)?;
    for (title, due) in HARD_TASKS {
        let due = due
            .map(|d| timeparse::resolve(d, clock::now()).map_err(|e| anyhow!(e)))
            .transpose()?
            .map(|d| d.format(FORMAT).to_string());
        agent.tools.db.add(title, due.as_deref(), None)?;
    }
    let hard_missed = run(&mut agent, HARD)?;
    let mut wrong_types = Vec::new();
    for (i, (text, word, category)) in TYPES.iter().enumerate() {
        // On its own, so that no other task matches the word.
        for t in agent.tools.db.list(&Default::default())? {
            agent.tools.db.delete(t.id)?;
        }
        let session = format!("type{i}");
        let reply = agent.handle(&session, text, None)?;
        if let Some(q) = &reply.question {
            let first = Question::button_message(&q.id, &q.answers[0].value);
            agent.handle(&session, &first, None)?;
        }
        let got = find(&agent.tools.db, word).map(|t| t.category);
        if got.as_ref() != Ok(category) {
            let got = got.map_or_else(|e| e, |c| c.name().into());
            wrong_types.push(format!("{text:?}: {got}, expected {}", category.name()));
        }
    }
    let mut sorted = times.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(Bench {
        load,
        accurate: basic_missed == 0 && hard_missed <= HARD_MISSES,
        passed: times.len() - failures.len(),
        total: times.len(),
        failures,
        wrong_types,
        median: sorted[sorted.len() / 2],
        slowest: *sorted.last().unwrap(),
    })
}

/// Records the choice in the local overrides file, keeping anything else in it.
fn write_local(
    explicit: Option<&str>,
    c: &Candidate,
    hw: &Hardware,
    timeout_secs: u64,
    bench: Option<&Bench>,
) -> Result<std::path::PathBuf> {
    let path = thunderhead::config::local_path(&thunderhead::config::source_for(explicit));
    let mut table: toml::Table = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
        Err(_) => toml::Table::new(),
    };
    let llm = table
        .entry("llm")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let llm = llm
        .as_table_mut()
        .ok_or_else(|| anyhow!("[llm] in {} isn't a table", path.display()))?;
    llm.insert("model".into(), toml::Value::String(c.tag.to_string()));
    llm.insert(
        "timeout_secs".into(),
        toml::Value::Integer(timeout_secs as i64),
    );
    let tested = match bench {
        Some(b) => format!(
            "tested {}/{} right, typically {:.1}s per request",
            b.passed, b.total, b.median
        ),
        None => "not tested".into(),
    };
    let header = format!(
        "# Machine-specific settings, layered over todo.toml. Not committed.\n\
         # [llm] written by `todod tune` on {}: {}\n\
         # {} {tested}.\n\
         # Remove [llm] model to go back to todo.toml's.\n\n",
        clock::now().format("%Y-%m-%d %H:%M"),
        hw.summary(),
        c.tag,
    );
    std::fs::write(&path, header + &toml::to_string(&table)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(ram: f64, gpu: Gpu) -> Hardware {
        Hardware {
            os: "test".into(),
            cpu: "cpu".into(),
            cores: 8,
            ram_gb: ram,
            gpu,
        }
    }

    fn nvidia(vram: f64) -> Gpu {
        Gpu::Nvidia {
            name: "RTX".into(),
            count: 1,
            vram_gb: vram,
        }
    }

    fn best(h: &Hardware) -> (&'static str, Placement) {
        let (c, p) = plan(h).remove(0);
        (c.tag, p)
    }

    #[test]
    fn picks_by_machine() {
        // This MacBook: the 4B, as before.
        assert_eq!(
            best(&hw(8.0, Gpu::Apple)),
            ("qwen3:4b-instruct", Placement::Unified)
        );
        assert_eq!(best(&hw(16.0, Gpu::Apple)).0, "qwen3:4b-instruct-2507-q8_0");
        assert_eq!(best(&hw(32.0, Gpu::Apple)).0, "qwen3:30b-instruct");
        assert_eq!(
            best(&hw(64.0, Gpu::Apple)).0,
            "qwen3:30b-a3b-instruct-2507-q8_0"
        );
        assert_eq!(
            best(&hw(192.0, Gpu::Apple)).0,
            "qwen3:30b-a3b-instruct-2507-q8_0"
        );
        assert_eq!(best(&hw(256.0, Gpu::Apple)).0, "qwen3:235b-instruct");

        // The 8 GB home server, and bigger CPU-only boxes.
        assert_eq!(
            best(&hw(8.0, Gpu::None)),
            ("qwen3:4b-instruct", Placement::Cpu)
        );
        assert_eq!(best(&hw(16.0, Gpu::None)).0, "qwen3:4b-instruct-2507-q8_0");
        assert_eq!(best(&hw(32.0, Gpu::None)).0, "qwen3:30b-instruct");
        assert_eq!(
            best(&hw(64.0, Gpu::None)),
            ("qwen3:30b-a3b-instruct-2507-q8_0", Placement::Cpu)
        );
        // Never the 235B on a CPU, however much RAM.
        assert_eq!(
            best(&hw(512.0, Gpu::None)).0,
            "qwen3:30b-a3b-instruct-2507-q8_0"
        );

        // GPUs.
        assert_eq!(
            best(&hw(64.0, nvidia(24.0))),
            ("qwen3:30b-a3b-instruct-2507-q8_0", Placement::Split)
        );
        assert_eq!(
            plan(&hw(64.0, nvidia(24.0)))[1],
            (LADDER[2].clone(), Placement::Gpu)
        );
        assert_eq!(
            best(&hw(16.0, nvidia(24.0))),
            ("qwen3:30b-instruct", Placement::Gpu)
        );
        assert_eq!(
            best(&hw(256.0, nvidia(160.0))),
            ("qwen3:235b-instruct", Placement::Gpu)
        );

        // Too small for anything: the smallest anyway.
        assert_eq!(best(&hw(4.0, Gpu::None)).0, "qwen3:4b-instruct");
    }

    #[test]
    fn disk_limits_downloads() {
        let c = &LADDER[2]; // 18.6 GB
        assert!(disk_too_small(c, Some(20.0)));
        assert!(!disk_too_small(c, Some(21.0)));
        assert!(!disk_too_small(c, None));
    }

    #[test]
    fn parses_system_info() {
        assert_eq!(
            parse_meminfo("MemTotal:       65843296 kB\nMemFree: 1 kB\n").map(|g| g.round()),
            Some(63.0)
        );
        assert_eq!(
            parse_nvidia_smi("NVIDIA GeForce RTX 4090, 24564\nNVIDIA GeForce RTX 4090, 24564\n"),
            Some(Gpu::Nvidia {
                name: "NVIDIA GeForce RTX 4090".into(),
                count: 2,
                vram_gb: 2.0 * 24564.0 / 1024.0
            })
        );
        assert_eq!(parse_nvidia_smi(""), None);
    }
}
