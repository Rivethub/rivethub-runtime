use std::path::PathBuf;

use kernel::flagged::FlaggedError;
use kernel::flagged::FlaggedJobs;
use memory_postgres::PostgresMemory;

use super::parse::MemoryCommand;
use super::parse::nonempty;
use super::parse::reject;
use super::parse::unbounded;
use super::target::Kind;
use super::target::Target;
use super::target::resolve;
use crate::Error;
use crate::Report;
use crate::argv::Scan;
use crate::argv::Taken;
use config::Environment;

pub(super) struct Args {
    tasks: Vec<String>,
    error: Option<String>,
    limit: Option<u32>,
    dry_run: bool,
    json: bool,
    sqlite: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct Outcome {
    matched: usize,
    requeued: usize,
    skipped: usize,
    dry_run: bool,
}

pub(super) fn parse(args: &[String]) -> Result<MemoryCommand, Error> {
    let mut scan = Scan::new(args);
    let mut parsed = Args {
        tasks: Vec::new(),
        error: None,
        limit: None,
        dry_run: false,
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
        match scan.option("--task", None) {
            Taken::Value(value) => {
                parsed.tasks.push(value);
                continue;
            }
            Taken::Missing => return Err(Error::TaskRequired),
            Taken::Absent => {}
        }
        match scan.option("--error", None) {
            Taken::Value(value) => {
                parsed.error = Some(value);
                continue;
            }
            Taken::Missing => return Err(Error::ErrorSubstringRequired),
            Taken::Absent => {}
        }
        match scan.option("--limit", None) {
            Taken::Value(value) => {
                parsed.limit = unbounded(&value)?;
                continue;
            }
            Taken::Missing => return Err(Error::LimitInteger),
            Taken::Absent => {}
        }
        if scan.flag("--dry-run") {
            parsed.dry_run = true;
            continue;
        }
        if scan.flag("--json") {
            parsed.json = true;
            continue;
        }
        return Err(reject(&scan));
    }
    Ok(MemoryCommand::RetryFlagged(parsed))
}

pub(super) async fn run(args: Args, env: &Environment) -> Result<Report, Error> {
    let Target::Postgres(url) = resolve(env, args.sqlite.clone(), Kind::Postgres)? else {
        return Err(Error::PostgresUrlRequired);
    };
    let store = PostgresMemory::connect(&url).await?;
    let outcome = retry(&store, &args).await?;
    if args.json {
        return Ok(Report::success(format!(
            "{}\n",
            serde_json::to_string(&outcome)?
        )));
    }
    Ok(Report::success(if outcome.dry_run {
        format!("would requeue {} flagged job(s)\n", outcome.matched)
    } else {
        format!(
            "requeued {} flagged job(s), skipped {}\n",
            outcome.requeued, outcome.skipped
        )
    }))
}

async fn retry(store: &dyn FlaggedJobs, args: &Args) -> Result<Outcome, FlaggedError> {
    let needle = args.error.as_deref().map(str::to_lowercase);
    let mut matched: Vec<_> = store
        .flagged()
        .await?
        .into_iter()
        .filter(|job| args.tasks.is_empty() || args.tasks.contains(&job.task))
        .filter(|job| {
            needle
                .as_deref()
                .is_none_or(|needle| job.error.to_lowercase().contains(needle))
        })
        .collect();
    if let Some(limit) = args.limit {
        matched.truncate(limit as usize);
    }
    let mut outcome = Outcome {
        matched: matched.len(),
        requeued: 0,
        skipped: 0,
        dry_run: args.dry_run,
    };
    if args.dry_run {
        return Ok(outcome);
    }
    for job in matched {
        match store.retry(job.id).await {
            Ok(()) => outcome.requeued += 1,
            Err(FlaggedError::Missing(_)) => outcome.skipped += 1,
            Err(error) => return Err(error),
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use jiff::Timestamp;
    use kernel::flagged::FlaggedId;
    use kernel::flagged::FlaggedJob;
    use kernel::queue::Job;
    use parking_lot::Mutex;

    use super::*;

    struct Fake {
        jobs: Vec<FlaggedJob>,
        vanished: Vec<i64>,
        retried: Mutex<Vec<i64>>,
    }

    fn job(id: i64, task: &str, error: &str) -> FlaggedJob {
        FlaggedJob {
            id: FlaggedId::new(id),
            task: task.to_owned(),
            key: None,
            subject: None,
            payload: wire::JsonObject::default(),
            error: error.to_owned(),
            failures: 5,
            first_failed_at: None,
            last_failed_at: Timestamp::UNIX_EPOCH,
            flagged_at: Timestamp::UNIX_EPOCH,
        }
    }

    #[async_trait]
    impl FlaggedJobs for Fake {
        async fn flagged(&self) -> Result<Vec<FlaggedJob>, FlaggedError> {
            Ok(self.jobs.clone())
        }

        async fn retry(&self, id: FlaggedId) -> Result<(), FlaggedError> {
            if self.vanished.contains(&i64::from(id)) {
                return Err(FlaggedError::Missing(id));
            }
            self.retried.lock().push(i64::from(id));
            Ok(())
        }

        async fn dismiss(&self, _: FlaggedId, _: Timestamp) -> Result<(), FlaggedError> {
            unreachable!()
        }

        async fn queue_unless_flagged(&self, _: &Job) -> Result<bool, FlaggedError> {
            unreachable!()
        }
    }

    fn fake(vanished: &[i64]) -> Fake {
        Fake {
            jobs: vec![
                job(1, "extract-entities", "Maximum context length exceeded"),
                job(2, "extract-entities", "maximum context length exceeded"),
                job(3, "extract-entities", "connection reset"),
                job(4, "extract-wiki", "maximum context length exceeded"),
            ],
            vanished: vanished.to_vec(),
            retried: Mutex::new(Vec::new()),
        }
    }

    fn args(tasks: &[&str], error: Option<&str>, limit: Option<u32>, dry_run: bool) -> Args {
        Args {
            tasks: tasks.iter().map(|task| (*task).to_owned()).collect(),
            error: error.map(str::to_owned),
            limit,
            dry_run,
            json: false,
            sqlite: None,
        }
    }

    #[tokio::test]
    async fn filters_by_task_and_error_substring_ignoring_case() {
        let store = fake(&[]);
        let outcome = retry(
            &store,
            &args(&["extract-entities"], Some("MAXIMUM context"), None, false),
        )
        .await
        .expect("retry");
        assert_eq!(
            outcome,
            Outcome {
                matched: 2,
                requeued: 2,
                skipped: 0,
                dry_run: false
            }
        );
        assert_eq!(*store.retried.lock(), vec![1, 2]);
    }

    #[tokio::test]
    async fn dry_run_retries_nothing() {
        let store = fake(&[]);
        let outcome = retry(&store, &args(&[], Some("context"), None, true))
            .await
            .expect("retry");
        assert_eq!((outcome.matched, outcome.requeued), (3, 0));
        assert!(store.retried.lock().is_empty());
    }

    #[tokio::test]
    async fn limit_caps_the_matches() {
        let store = fake(&[]);
        let outcome = retry(&store, &args(&[], None, Some(2), false))
            .await
            .expect("retry");
        assert_eq!((outcome.matched, outcome.requeued), (2, 2));
        assert_eq!(*store.retried.lock(), vec![1, 2]);
    }

    #[tokio::test]
    async fn a_vanished_job_is_skipped() {
        let store = fake(&[2]);
        let outcome = retry(&store, &args(&["extract-entities"], None, None, false))
            .await
            .expect("retry");
        assert_eq!(
            (outcome.matched, outcome.requeued, outcome.skipped),
            (3, 2, 1)
        );
        assert_eq!(*store.retried.lock(), vec![1, 3]);
    }
}
