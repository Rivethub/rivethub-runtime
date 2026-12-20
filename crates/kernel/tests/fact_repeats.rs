use jiff::SignedDuration;
use jiff::Timestamp;
use kernel::facts::Author;
use kernel::facts::Claim;
use kernel::facts::FactId;
use kernel::facts::FactKey;
use kernel::facts::FactState;
use kernel::facts::FactValue;
use kernel::facts::Said;
use kernel::facts::StoredClaim;
use kernel::facts::adds_nothing;
use kernel::facts::facts_as_of;
use kernel::facts::repeats;
use kernel::facts::timeline;
use kernel::owner::Owner;
use kernel::review::fact_reviews;
use uuid::Uuid;
use values::HarnessId;
use values::SessionId;
use values::SessionKey;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const OWNERS: [&str; 2] = ["phil", "coco"];

fn minutes(count: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + values::time::elapsed_days(20_000) + SignedDuration::from_mins(count)
}

fn session(n: u64) -> SessionKey {
    SessionId::new(
        HarnessId::ClaudeCode,
        &format!("00000000-0000-4000-8000-0000000000{n:02}"),
    )
    .into()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

#[derive(Clone)]
struct Row {
    stored: StoredClaim,
    claim: Claim,
}

fn row(
    fact: FactId,
    value: &str,
    said: Said,
    readers: Readers,
    at: i64,
    recorded: i64,
) -> TestResult<Row> {
    let author = match (&said, readers) {
        (Said::You { pinned, .. }, _) => Author::Person { pinned: *pinned },
        (
            Said::Writer {
                session, settled, ..
            },
            Readers { owner, spaces },
        ) => Author::Session {
            session: session.as_str().to_owned(),
            settled: *settled,
            owner,
            spaces,
        },
    };
    Ok(Row {
        stored: StoredClaim {
            id: Uuid::new_v4(),
            value: value.to_owned(),
            at: minutes(at),
            recorded_at: minutes(recorded),
            author,
            kept: false,
        },
        claim: Claim {
            fact,
            key: FactKey::new("role")?,
            value: FactValue::new(value)?,
            said,
            at: minutes(at),
            recorded_at: minutes(recorded),
        },
    })
}

fn writer(
    fact: FactId,
    value: &str,
    from: u64,
    readers: Readers,
    at: i64,
    recorded: i64,
) -> TestResult<Row> {
    let said = Said::Writer {
        session: session(from),
        summary: Uuid::new_v4(),
        evidence: None,
        settled: true,
    };
    row(fact, value, said, readers, at, recorded)
}

struct Readers {
    owner: String,
    spaces: Vec<String>,
}

fn private(owner: &str) -> Readers {
    Readers {
        owner: owner.to_owned(),
        spaces: Vec::new(),
    }
}

fn random_history(rng: &mut Rng) -> TestResult<Vec<Row>> {
    let fact = FactId::random();
    let count = 3 + rng.next(22);
    let mut rows = Vec::new();
    let mut at = 0_i64;
    for recorded in 0..count {
        let value = *["a", "a", "a", "b", "c"]
            .get(usize::try_from(rng.next(5))?)
            .ok_or("value")?;
        at += i64::try_from(rng.next(4))? * i64::try_from(rng.next(900))?;
        let when = if rng.next(6) == 0 {
            at - i64::try_from(rng.next(2_000))?
        } else {
            at
        };
        let owner = if rng.next(5) == 0 { "coco" } else { "phil" }.to_owned();
        let spaces = match rng.next(10) {
            0 => vec!["crew".to_owned()],
            1 => vec!["home".to_owned()],
            _ => Vec::new(),
        };
        let readers = Readers { owner, spaces };
        let recorded = i64::try_from(recorded)? * 3;
        let said = match rng.next(20) {
            0 => Said::You {
                by: Owner::new("phil".into())?,
                pinned: rng.next(2) == 0,
            },
            1 => Said::Writer {
                session: session(1 + rng.next(4)),
                summary: Uuid::new_v4(),
                evidence: None,
                settled: false,
            },
            _ => Said::Writer {
                session: session(1 + rng.next(4)),
                summary: Uuid::new_v4(),
                evidence: None,
                settled: true,
            },
        };
        rows.push(row(fact, value, said, readers, when, recorded)?);
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy)]
struct Reader {
    owner: Option<&'static str>,
    spaces: &'static [&'static str],
}

fn sees(author: &Author, viewer: Option<Reader>) -> bool {
    match (author, viewer) {
        (Author::Person { .. }, _) | (_, None) => true,
        (Author::Session { owner, spaces, .. }, Some(viewer)) => {
            viewer.owner == Some(owner.as_str())
                || spaces
                    .iter()
                    .any(|space| viewer.spaces.contains(&space.as_str()))
        }
    }
}

fn readers_of(rows: &[Row], viewer: Option<Reader>) -> Vec<Claim> {
    let mut claims: Vec<Claim> = rows
        .iter()
        .filter(|row| sees(&row.stored.author, viewer))
        .map(|row| row.claim.clone())
        .collect();
    claims.sort_by(|left, right| {
        left.at
            .cmp(&right.at)
            .then(left.recorded_at.cmp(&right.recorded_at))
    });
    claims
}

fn shown(states: Vec<FactState>, cut: bool) -> Vec<String> {
    states
        .into_iter()
        .map(|state| {
            let candidates: Vec<String> = if cut {
                state
                    .candidates
                    .iter()
                    .map(|support| support.value.as_str().to_owned())
                    .collect()
            } else {
                state
                    .candidates
                    .iter()
                    .map(|support| format!("{support:?}"))
                    .collect()
            };
            format!(
                "{} since {} pinned {} previous {:?} candidates {candidates:?}",
                state.value.as_str(),
                state.since,
                state.pinned,
                state.previous
            )
        })
        .collect()
}

fn viewers() -> Vec<Option<Reader>> {
    let mut viewers = vec![None];
    for owner in [None, Some(OWNERS[0]), Some(OWNERS[1])] {
        for spaces in [&[][..], &["crew"], &["home"], &["crew", "home"]] {
            viewers.push(Some(Reader { owner, spaces }));
        }
    }
    viewers
}

fn readers_see_the_same(full: &[Row], kept: &[Row], label: &str, versions: bool) {
    for viewer in viewers() {
        let before = readers_of(full, viewer);
        let after = readers_of(kept, viewer);
        assert_eq!(
            shown(facts_as_of(&before, None), false),
            shown(facts_as_of(&after, None), false),
            "{label}: current fact for {viewer:?}"
        );
        assert_eq!(
            timeline(&before, None),
            timeline(&after, None),
            "{label}: timeline for {viewer:?}"
        );
        let keys = |claims: &[Claim]| -> Vec<String> {
            fact_reviews(claims, minutes(10_000))
                .into_iter()
                .map(|review| format!("{:?}", review.key))
                .collect()
        };
        if versions {
            assert_eq!(
                keys(&before),
                keys(&after),
                "{label}: review keys for {viewer:?}"
            );
        }
        for cut in before.iter().map(|claim| claim.at) {
            assert_eq!(
                shown(facts_as_of(&before, Some(cut)), true),
                shown(facts_as_of(&after, Some(cut)), true),
                "{label}: fact as of {cut} for {viewer:?}"
            );
            assert_eq!(
                timeline(&before, Some(cut)),
                timeline(&after, Some(cut)),
                "{label}: timeline as of {cut} for {viewer:?}"
            );
        }
    }
}

fn without(rows: &[Row], gone: &[Uuid]) -> Vec<Row> {
    rows.iter()
        .filter(|row| !gone.contains(&row.stored.id))
        .cloned()
        .collect()
}

fn stored(rows: &[Row]) -> Vec<StoredClaim> {
    rows.iter().map(|row| row.stored.clone()).collect()
}

#[test]
fn removing_repeats_changes_nothing_any_reader_sees() -> TestResult {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut removed = 0;
    for round in 0..2_000 {
        let full = random_history(&mut rng)?;
        let gone = repeats(&stored(&full));
        removed += gone.len();
        let kept = without(&full, &gone);
        readers_see_the_same(&full, &kept, &format!("round {round}"), true);
        assert_eq!(
            repeats(&stored(&kept)),
            Vec::<Uuid>::new(),
            "round {round}: a second pass removes nothing"
        );
    }
    assert!(
        removed > 500,
        "the histories hold repeats to remove, removed {removed}"
    );
    Ok(())
}

#[test]
fn a_claim_that_adds_nothing_changes_nothing_any_reader_sees() -> TestResult {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut skipped = 0;
    for round in 0..2_000 {
        let mut full = random_history(&mut rng)?;
        let index = usize::try_from(rng.next(u64::try_from(full.len())?))?;
        let mut last = full.remove(index);
        last.stored.recorded_at = minutes(9_000);
        last.claim.recorded_at = minutes(9_000);
        let held = without(&full, &repeats(&stored(&full)));
        if adds_nothing(&stored(&held), &last.stored) {
            skipped += 1;
            let mut with = held.clone();
            with.push(last);
            readers_see_the_same(&with, &held, &format!("round {round}"), false);
        }
    }
    assert!(skipped > 40, "some claims add nothing, skipped {skipped}");
    Ok(())
}

#[test]
fn a_run_keeps_its_first_and_latest_claim() -> TestResult {
    let fact = FactId::random();
    let phil = || private("phil");
    let day = 24 * 60;
    let rows = vec![
        writer(fact, "a", 1, phil(), 0, 0)?,
        writer(fact, "a", 2, phil(), 2 * day, 1)?,
        writer(fact, "a", 3, phil(), 4 * day, 2)?,
        writer(fact, "a", 4, phil(), 6 * day, 3)?,
    ];
    let gone = repeats(&stored(&rows));
    let ids: Vec<Uuid> = rows.iter().map(|row| row.stored.id).collect();
    assert_eq!(
        gone,
        ids.get(1..3).ok_or("ids")?,
        "only the two inside the run go"
    );
    Ok(())
}

#[test]
fn a_late_other_value_inside_a_run_keeps_both_sides() -> TestResult {
    let fact = FactId::random();
    let phil = || private("phil");
    let day = 24 * 60;
    let monday = writer(fact, "a", 1, phil(), 0, 0)?;
    let wednesday = writer(fact, "a", 2, phil(), 2 * day, 1)?;
    let late = writer(fact, "b", 3, phil(), day, 2)?;
    let rows = vec![monday, wednesday, late.clone()];
    assert!(!adds_nothing(
        &stored(rows.get(..2).ok_or("rows")?),
        &late.stored
    ));
    assert_eq!(repeats(&stored(&rows)), Vec::<Uuid>::new());
    let changes: Vec<String> = timeline(&readers_of(&rows, None), None)
        .into_iter()
        .rev()
        .map(|event| format!("{:?}", event.change))
        .filter(|change| change.starts_with("Became"))
        .collect();
    assert_eq!(changes.len(), 3, "a, then b, then a again: {changes:?}");
    let state = facts_as_of(&readers_of(&rows, None), None);
    assert_eq!(state.first().map(|state| state.value.as_str()), Some("a"));
    Ok(())
}

#[test]
fn a_restatement_another_reader_cannot_see_stays() -> TestResult {
    let fact = FactId::random();
    let day = 24 * 60;
    let rows = vec![
        writer(fact, "a", 1, private("phil"), 0, 0)?,
        writer(fact, "a", 2, private("coco"), 2 * day, 1)?,
        writer(fact, "a", 3, private("phil"), 4 * day, 2)?,
        writer(fact, "a", 4, private("phil"), 6 * day, 3)?,
    ];
    let gone = repeats(&stored(&rows));
    let coco = rows.get(1).ok_or("coco")?.stored.id;
    let phil_inside = rows.get(2).ok_or("phil")?.stored.id;
    assert!(!gone.contains(&coco), "coco's only claim stays for coco");
    assert_eq!(gone, [phil_inside], "phil's inside claim goes");
    Ok(())
}

fn current(rows: &[Row], viewer: Option<Reader>) -> Vec<String> {
    facts_as_of(&readers_of(rows, viewer), None)
        .into_iter()
        .map(|state| format!("{} pinned {}", state.value.as_str(), state.pinned))
        .collect()
}

#[test]
fn writing_claims_one_by_one_keeps_the_current_value() -> TestResult {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for round in 0..2_000 {
        let full = random_history(&mut rng)?;
        let mut held: Vec<Row> = Vec::new();
        for next in &full {
            if adds_nothing(&stored(&held), &next.stored) {
                continue;
            }
            held.push(next.clone());
            held = without(&held, &repeats(&stored(&held)));
        }
        for viewer in viewers() {
            assert_eq!(
                current(&full, viewer),
                current(&held, viewer),
                "round {round}: {viewer:?}"
            );
        }
    }
    Ok(())
}
