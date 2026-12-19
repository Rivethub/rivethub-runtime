use std::path::PathBuf;

use kernel::tenancy::Scope;
use memory_postgres::PostgresMemory;
use memory_postgres::fact_repeats::FactRepeats;

use super::parse::MemoryCommand;
use super::parse::nonempty;
use super::parse::reject;
use super::target::Kind;
use super::target::Target;
use super::target::resolve;
use crate::Error;
use crate::Report;
use crate::argv::Scan;
use crate::argv::Taken;
use config::Environment;

pub(super) struct Args {
    apply: bool,
    json: bool,
    sqlite: Option<PathBuf>,
}

#[derive(serde::Serialize)]
struct Outcome {
    #[serde(flatten)]
    counts: FactRepeats,
    kept: u64,
    dry_run: bool,
}

pub(super) fn parse(args: &[String]) -> Result<MemoryCommand, Error> {
    let mut scan = Scan::new(args);
    let mut parsed = Args {
        apply: false,
        json: false,
        sqlite: None,
    };
    while scan.current().is_some() {
        match scan.option("--sqlite", None) {
            Taken::Value(value) => {
                parsed.sqlite = Some(nonempty(&value, Error::SqliteRequired)?);
                continue;
            }
            Taken::Missing => return Err(Error::SqliteRequired),
            Taken::Absent => {}
        }
        if scan.flag("--apply") {
            parsed.apply = true;
            continue;
        }
        if scan.flag("--json") {
            parsed.json = true;
            continue;
        }
        return Err(reject(&scan));
    }
    Ok(MemoryCommand::PruneFactRepeats(parsed))
}

pub(super) async fn run(args: Args, env: &Environment) -> Result<Report, Error> {
    let Target::Postgres(url) = resolve(env, args.sqlite.clone(), Kind::Postgres)? else {
        return Err(Error::PostgresUrlRequired);
    };
    let store = PostgresMemory::connect(&url).await?;
    let counts = Scope::Maintenance
        .run(async {
            if args.apply {
                store.prune_fact_repeats().await
            } else {
                store.fact_repeats().await
            }
        })
        .await?;
    let outcome = Outcome {
        kept: counts.claims - counts.repeats,
        counts,
        dry_run: !args.apply,
    };
    if args.json {
        return Ok(Report::success(format!(
            "{}\n",
            serde_json::to_string(&outcome)?
        )));
    }
    Ok(Report::success(human(&outcome)))
}

fn human(outcome: &Outcome) -> String {
    let FactRepeats {
        claims,
        repeats,
        removed,
    } = outcome.counts;
    if outcome.dry_run {
        format!(
            "{claims} fact claim(s): {repeats} repeat the value before them and would be removed, \
             {kept} start a fact or change it and stay; run again with --apply to remove them\n",
            kept = outcome.kept
        )
    } else {
        format!(
            "removed {removed} of {repeats} repeated fact claim(s) found among {claims}; \
             {kept} start a fact or change it and stay\n",
            kept = outcome.kept
        )
    }
}
