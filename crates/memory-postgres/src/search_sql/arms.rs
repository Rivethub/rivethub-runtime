use super::*;
use crate::search_lanes::{Half, Inputs, lexical_plan};

pub(crate) struct ArmContext<'a> {
    pub(crate) options: &'a SearchOptions,
    pub(crate) tag_filter: Option<&'a TagFilter>,
    pub(crate) patience: Patience,
}

impl SearchRead<'_> {
    pub(crate) async fn arm_rows(
        &mut self,
        options: &SearchOptions,
        kind: ArmKind,
        tag_filter: Option<&TagFilter>,
        query_vector: Option<&[f32]>,
    ) -> Result<Vec<ArmRow>, Error> {
        let units = lexical_plan(kind, options.scope, Patience::Asked);
        let inputs = Inputs {
            options,
            tag_filter,
            query: query_vector,
        };
        self.run_plan(&units, &inputs).await?.lexical(kind)
    }

    pub(crate) async fn optional_literal_rows(
        &mut self,
        options: &SearchOptions,
        tag_filter: Option<&TagFilter>,
        query_vector: Option<&[f32]>,
    ) -> Result<Option<Vec<ArmRow>>, Error> {
        let units = lexical_plan(ArmKind::Trigram, options.scope, Patience::Optional);
        let inputs = Inputs {
            options,
            tag_filter,
            query: query_vector,
        };
        self.run_plan(&units, &inputs)
            .await?
            .optional_lexical(ArmKind::Trigram)
    }
}

pub(crate) async fn lexical_half(
    conn: &mut sqlx::PgConnection,
    context: &ArmContext<'_>,
    kind: ArmKind,
    half: Half,
    query_vector: Option<&[f32]>,
) -> Result<crate::search_lanes::Contained, Error> {
    if !matches!(kind, ArmKind::Trigram | ArmKind::Regex) {
        return half_rows(conn, context, kind, half, query_vector)
            .await
            .map(Ok);
    }
    let mut savepoint = conn
        .begin()
        .await
        .map_err(|source| Error::operation("search savepoint", source))?;
    sqlx::query("select set_config('statement_timeout', $1, true)")
        .bind(context.patience.statement_timeout())
        .execute(&mut *savepoint)
        .await
        .map_err(|source| Error::operation("search savepoint", source))?;
    let found = half_rows(&mut savepoint, context, kind, half, query_vector).await;
    savepoint
        .rollback()
        .await
        .map_err(|source| Error::operation("search savepoint", source))?;
    Ok(found)
}

async fn half_rows(
    tx: &mut sqlx::PgConnection,
    context: &ArmContext<'_>,
    kind: ArmKind,
    half: Half,
    query_vector: Option<&[f32]>,
) -> Result<Vec<ArmRow>, Error> {
    use SearchTable::{Legacy, Message, Passage};
    let text_search = matches!(kind, ArmKind::Fts | ArmKind::FtsExplicit);
    let tables: &[SearchTable] = match half {
        Half::Messages => &[Message],
        Half::Summaries => &[Legacy, Passage],
    };
    let candidates = if text_search {
        crate::search_cap::capped_candidates(tx, context, tables, kind == ArmKind::Fts).await?
    } else {
        None
    };
    let mut rows = Vec::new();
    for &table in tables {
        rows.append(
            &mut SearchRead::arm_table(
                tx,
                context,
                kind,
                table,
                query_vector,
                candidates.as_deref(),
            )
            .await?,
        );
    }
    if half == Half::Summaries {
        sort_lexical(&mut rows, kind, candidates.is_some());
        rows.truncate(usize::try_from(hybrid_pool(context.options.limit))?);
    }
    Ok(rows)
}

impl SearchRead<'_> {
    #[expect(clippy::too_many_lines)]
    async fn arm_table(
        tx: &mut sqlx::PgConnection,
        context: &ArmContext<'_>,
        kind: ArmKind,
        table: SearchTable,
        query_vector: Option<&[f32]>,
        candidates: Option<&[uuid::Uuid]>,
    ) -> Result<Vec<ArmRow>, Error> {
        let options = context.options;
        let tag_filter = context.tag_filter;
        let pool = hybrid_pool(options.limit);
        let is_message = table.is_message();
        let alias = table.alias();
        let literal = LiteralText::of(options, table);
        let tokens = if kind == ArmKind::Trigram {
            literal_tokens(&options.text, context.patience == Patience::Optional)
        } else {
            Vec::new()
        };
        if kind == ArmKind::Trigram && tokens.is_empty() {
            return Ok(Vec::new());
        }
        if kind == ArmKind::Trigram
            && is_message
            && let Some(rows) =
                crate::search_recent::recent_literals(tx, context, &tokens, query_vector, pool)
                    .await?
        {
            return Ok(rows);
        }
        let text_search = matches!(kind, ArmKind::Fts | ArmKind::FtsExplicit);
        let mut query = QueryBuilder::new("");
        push_select_prefix(&mut query, table, false);
        query.push(format!("{} AS newest, ", table.newest()));
        match kind {
            ArmKind::Fts | ArmKind::FtsExplicit => {
                query.push(format!(
                    "ts_rank_cd({alias}.content_tsv, plainto_tsquery('english', "
                ));
                query.push_bind(options.text.clone());
                query.push(if is_message {
                    "), 32)::float8"
                } else {
                    "))::float8"
                });
            }
            ArmKind::Trigram => push_literal_score(&mut query, &tokens, literal),
            ArmKind::Regex => {
                query.push("1.0::float8");
            }
        }
        query.push(" AS score, ");
        if let Some(vector) = query_vector.map(HalfVector::from_f32_slice) {
            let distance = format!("{alias}.embedding");
            push_embedded_semantic(&mut query, &distance, alias, &vector);
        } else {
            query.push(semantic_floor(alias));
            query.push("::float8 AS semantic, ");
        }
        query.push(format!("{} FROM {}", recency_columns(table), table.from()));
        if text_search {
            crate::search_fts::push_fts_where(&mut query, context, table, kind == ArmKind::Fts);
            if let Some(candidates) = candidates {
                query.push(format!(" AND {alias}.id = ANY("));
                query.push_bind(candidates);
                query.push(")");
            }
        } else {
            query.push(" WHERE ");
            if let Some(filter) = tag_filter {
                filter.push_condition(&mut query, is_message);
            } else {
                query.push("true");
            }
            match kind {
                ArmKind::Trigram => push_literal_match(&mut query, &tokens, literal),
                ArmKind::Regex => push_pattern_match(&mut query, &options.text, literal),
                ArmKind::Fts | ArmKind::FtsExplicit => {}
            }
            table.push_eligibility(&mut query);
            push_time_conditions(&mut query, options, table);
            push_scope_conditions(&mut query, options, is_message);
        }
        query.push(" ORDER BY ");
        if kind == ArmKind::FtsExplicit && is_message {
            query.push("reasoning, ");
        }
        if candidates.is_some() {
            query.push(format!("score DESC, {} DESC LIMIT {pool}", table.newest()));
        } else if kind == ArmKind::Trigram {
            query.push(format!("score DESC, {} DESC LIMIT {pool}", table.time()));
        } else {
            query.push(format!("score DESC LIMIT {pool}"));
        }
        let fetched = query
            .build_query_as::<ArmSqlRow>()
            .fetch_all(tx)
            .await
            .map_err(|source| Error::operation("search", source))?;
        fetched
            .into_iter()
            .map(|row| row.into_arm(is_message))
            .collect()
    }
}

pub(crate) fn sort_lexical(rows: &mut [ArmRow], kind: ArmKind, capped: bool) {
    rows.sort_by(|a, b| {
        let by_score = b.arm_score.total_cmp(&a.arm_score);
        if kind == ArmKind::Trigram {
            by_score.then_with(|| b.created_at.cmp(&a.created_at))
        } else if capped {
            by_score.then_with(|| match (a.newest, b.newest) {
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (a, b) => b.cmp(&a),
            })
        } else {
            by_score
        }
    });
}
