use kernel::tenancy::Scope;
use memory_postgres::PostgresMemory;
use memory_postgres::fact_repeats::FactRepeats;

use super::parse::MemoryCommand;
use super::parse::reject;
use super::target::Kind;
use super::target::Target;
use super::target::resolve;
use crate::Error;
use crate::Report;
use crate::argv::Scan;
use config::Environment;

pub(super) struct Args {
    apply: bool,
    json: bool,
}

#[derive(serde::Serialize)]
struct Outcome {
    #[serde(flatten)]
    counts: FactRepeats,
    claims: u64,
    repeats: u64,
    kept: u64,
    dry_run: bool,
}

pub(super) fn parse(args: &[String]) -> Result<MemoryCommand, Error> {
    let mut scan = Scan::new(args);
    let mut parsed = Args {
        apply: false,
        json: false,
    };
    while scan.current().is_some() {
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
    let Target::Postgres(url) = resolve(env, None, Kind::Postgres)? else {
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
        claims: counts.claims(),
        repeats: counts.repeats(),
        kept: counts.claims() - counts.repeats(),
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
    let Outcome {
        counts,
        claims,
        repeats,
        kept,
        dry_run,
    } = outcome;
    let kinds = format!(
        "private {} of {}, shared {} of {}",
        counts.private.repeats, counts.private.claims, counts.shared.repeats, counts.shared.claims
    );
    if *dry_run {
        format!(
            "{claims} fact claim(s): {repeats} repeat a value no reader needs again and would be \
             removed ({kinds}); {kept} stay; run again with --apply to remove them\n"
        )
    } else {
        format!(
            "removed {removed} of {repeats} repeated fact claim(s) found among {claims} ({kinds}); \
             {kept} stay\n",
            removed = counts.removed
        )
    }
}
