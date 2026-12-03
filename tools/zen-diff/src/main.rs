mod case;
mod diff;
mod encode;
mod graph;
mod host;
mod matrix;
mod outcome;
mod policy;
mod report;
mod serve;
mod shrink;
mod support;
mod watchdog;

use crate::case::{Case, Dialect, Request};
use crate::graph::GraphRun;
use crate::host::Host;
use crate::matrix::{Depth, Families, Plan};
use crate::outcome::Guard;
use crate::policy::PolicyRun;
use crate::report::{Report, Status};
use crate::serve::Server;
use crate::shrink::Shrinker;
use crate::watchdog::Watchdog;
use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use zen_engine::EvaluationOptions;

#[derive(Parser)]
#[command(
    name = "zen-diff",
    about = "Runs decision graphs and policies on engine V1 and every V2 path, and reports where V2 differs"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Check(CheckArgs),
    Paths(CheckArgs),
    Shrink(ShrinkArgs),
    Modes,
    Serve(ServeArgs),
}

#[derive(Args, Clone)]
struct Target {
    #[arg(required = true)]
    cases: Vec<PathBuf>,
    #[arg(long)]
    rows: Option<PathBuf>,
    #[arg(long)]
    suite: Option<String>,
    #[arg(long, value_delimiter = ',')]
    goals: Option<Vec<String>>,
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "quick")]
    depth: Depth,
    #[arg(long, value_delimiter = ',')]
    sizes: Option<Vec<usize>>,
    #[arg(long, value_delimiter = ',')]
    modes: Vec<String>,
    #[arg(long, default_value = "2025-03-20T10:15:30Z")]
    now: String,
    #[arg(long, default_value = "UTC")]
    tz: String,
    #[arg(long, default_value_t = 10)]
    max: usize,
    #[arg(long, default_value_t = 120)]
    timeout: u64,
    #[arg(long, default_value_t = 60)]
    budget: u64,
    #[arg(long)]
    census: bool,
    #[arg(long)]
    ungated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Json,
    Text,
}

#[derive(Args, Clone)]
struct CheckArgs {
    #[command(flatten)]
    target: Target,
    #[arg(long, value_enum, default_value = "json")]
    format: Format,
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args, Clone)]
struct ServeArgs {
    #[arg(default_value = "../zen-parity")]
    dir: PathBuf,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 4780)]
    port: u16,
}

#[derive(Args, Clone)]
struct ShrinkArgs {
    #[command(flatten)]
    target: Target,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    out: Option<PathBuf>,
}

struct Session {
    host: Host,
    plan: Plan,
}

impl Session {
    fn new(target: &Target, census: bool) -> Result<Session> {
        std::env::set_var("TZ", &target.tz);
        let now = zen_engine::context::parse_instant(&target.now)
            .ok_or_else(|| anyhow!("--now {:?} is not an ISO instant", target.now))?;
        let options = EvaluationOptions {
            now: Some(now),
            ..Default::default()
        };
        Watchdog::start(Duration::from_secs(target.timeout));
        Ok(Session {
            host: Host::new(options, census || target.census, target.ungated, target.max)?,
            plan: Plan::new(
                target.depth,
                target.sizes.clone(),
                target.modes.clone(),
                (target.budget > 0).then(|| Duration::from_secs(target.budget)),
            ),
        })
    }

    fn cases(target: &Target) -> Vec<Result<Case, Report>> {
        target
            .cases
            .iter()
            .flat_map(|path| {
                let request = Request {
                    path,
                    rows: target.rows.as_deref(),
                    suite: target.suite.as_deref(),
                    goals: target.goals.as_deref(),
                    root: target.root.as_deref(),
                };
                match Case::load(&request) {
                    Ok(cases) => cases.into_iter().map(Ok).collect(),
                    Err(error) => vec![Err(Report::invalid(
                        &path.display().to_string(),
                        format!("{error:#}"),
                    ))],
                }
            })
            .collect()
    }

    fn check(&self, case: &Case) -> Report {
        self.check_with(case, &self.plan)
    }

    fn check_with(&self, case: &Case, plan: &Plan) -> Report {
        Watchdog::case(&format!("{} [{}]", case.source, case.name));
        let run = Guard::catch(|| match case.dialect {
            Dialect::Graph => GraphRun::report(case, plan, &self.host),
            Dialect::Policy => PolicyRun::report(case, plan, &self.host),
        });
        run.unwrap_or_else(|panic| {
            Report::invalid(
                &case.source,
                format!("[{}] harness panicked: {panic}", case.name),
            )
        })
    }
}

struct App;

impl App {
    fn run(cli: Cli) -> Result<i32> {
        match cli.command {
            Command::Modes => Self::modes(),
            Command::Serve(args) => Server::new(args.dir).run(&args.host, args.port).map(|()| 0),
            Command::Check(args) => Self::check(args, false),
            Command::Paths(args) => Self::check(args, true),
            Command::Shrink(args) => Self::shrink(args),
        }
    }

    fn modes() -> Result<i32> {
        let list = |families: &[(&str, &str)]| -> Value {
            families
                .iter()
                .map(|(name, about)| json!({"family": name, "about": about}))
                .collect()
        };
        let out = json!({
            "graph": list(&Families::GRAPH),
            "policy": list(&Families::POLICY),
            "naming": "family[:layout:encoding][@size]; --modes takes prefixes, e.g. --modes batch,columns.typed:nested",
            "layouts": {"flat": "one column per dotted leaf path", "lists": "lists of scalars as list columns", "nested": "lists of objects as list-of-struct columns", "structs": "objects as struct columns, nested to any depth"},
            "encodings": {"plain": "Built defaults", "arrow": "Decimal128, dictionary text, Temporal dates, bit offsets", "native": "I64/Scaled numbers, Strs text"},
            "sizes": {"quick": [17, 65], "full": [17, 65, 1025, 4097], "note": "the base row count always runs; rows are cycled to each size"},
            "exit": {"0": "all match", "1": "a difference", "2": "case could not run", "3": "timeout"},
        });
        println!("{out:#}");
        Ok(0)
    }

    fn check(args: CheckArgs, paths: bool) -> Result<i32> {
        let session = Session::new(&args.target, paths)?;
        let reports: Vec<Report> = Session::cases(&args.target)
            .into_iter()
            .map(|case| match case {
                Ok(case) => session.check(&case),
                Err(report) => report,
            })
            .collect();
        let status = reports
            .iter()
            .map(|r| r.status)
            .max()
            .unwrap_or(Status::Invalid);
        let summary = json!({
            "status": status,
            "cases": reports.len(),
            "diverged": reports.iter().filter(|r| r.status == Status::Diverge).count(),
            "gated": reports.iter().filter(|r| r.status == Status::Gated).count(),
            "invalid": reports.iter().filter(|r| r.status == Status::Invalid).count(),
            "reports": match paths {
                true => reports.iter().map(Self::paths).collect::<Vec<_>>(),
                false => reports.iter().map(|r| serde_json::to_value(r).unwrap_or_default()).collect(),
            },
        });
        if let Some(out) = &args.out {
            std::fs::write(out, format!("{summary:#}"))?;
        }
        match args.format {
            Format::Json => println!("{summary:#}"),
            Format::Text => reports.iter().for_each(|r| print!("{}", r.text())),
        }
        Ok(status.code())
    }

    fn paths(report: &Report) -> Value {
        json!({
            "case": report.case,
            "source": report.source,
            "status": report.status,
            "verdicts": report.verdicts,
            "modes": report.modes.iter().map(|m| json!({
                "mode": m.mode,
                "diverged": m.diverged,
                "paths": m.paths,
                "census": m.census,
            })).collect::<Vec<_>>(),
            "notes": report.notes,
        })
    }

    fn shrink(args: ShrinkArgs) -> Result<i32> {
        let session = Session::new(&args.target, false)?;
        let mut results = Vec::new();
        let mut status = Status::Match;
        for case in Session::cases(&args.target) {
            let case = match case {
                Ok(case) => case,
                Err(report) => {
                    status = status.max(report.status);
                    results.push(serde_json::to_value(&report)?);
                    continue;
                }
            };
            let report = session.check(&case);
            let Some(fingerprint) = Shrinker::target(&report, args.fingerprint.as_deref()) else {
                results.push(json!({"case": case.name, "status": report.status, "shrunk": null}));
                status = status.max(report.status);
                continue;
            };
            status = status.max(Status::Diverge);
            let plan = Plan {
                filter: vec![Shrinker::family(&fingerprint)],
                ..session.plan.clone()
            };
            let shrunk = Shrinker::new(&case, fingerprint)
                .shrink(|subset| session.check_with(subset, &plan));
            results.push(serde_json::to_value(&shrunk)?);
        }
        let out = match results.as_slice() {
            [single] => single.clone(),
            _ => Value::Array(results),
        };
        if let Some(path) = &args.out {
            let case = out.get("case").cloned().unwrap_or_else(|| out.clone());
            std::fs::write(path, format!("{case:#}"))?;
        }
        println!("{out:#}");
        Ok(status.code())
    }
}

fn main() {
    Guard::install();
    let code = App::run(Cli::parse()).unwrap_or_else(|error| {
        eprintln!("zen-diff: {error:#}");
        Status::Invalid.code()
    });
    std::process::exit(code);
}
