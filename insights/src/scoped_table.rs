//! One Lance dataset as one caller may read it: every scan keeps only the rows in the caller's
//! [`Scope`], and no filter of theirs that could fail is tried on any other row.
//!
//! Lance runs all the filters it is given as one expression, over rows the scope part has not
//! dropped yet (any fragment its `user_id` index does not cover). A filter that fails on a value,
//! such as a cast or a division, would then report a row the caller cannot see, by quoting it or
//! by failing at all. So the scan is given only filters that cannot fail, and DataFusion runs the
//! others above it, on the rows it returns. This is what `security_barrier` does for the
//! `insights.*` views in Postgres.

use std::sync::Arc;

use arrow_schema::SchemaRef;
use async_trait::async_trait;
use datafusion::catalog::{Session, TableProvider};
use datafusion::error::Result;
use datafusion::logical_expr::{Expr, Operator, TableProviderFilterPushDown, TableType, col, lit};
use datafusion::physical_plan::ExecutionPlan;
use lance::Dataset;
use lance::datafusion::LanceTableProvider;

use crate::scope::Scope;

#[derive(Debug)]
pub(crate) struct ScopedTable {
    dataset: LanceTableProvider,
    /// The rows the caller may see; `None` when that is all of them.
    scope: Option<Expr>,
}

impl ScopedTable {
    pub(crate) fn provider(dataset: Dataset, scope: &Scope) -> Arc<dyn TableProvider> {
        Arc::new(Self {
            dataset: LanceTableProvider::new(Arc::new(dataset), false, false),
            scope: scope_filter(scope),
        })
    }
}

/// The `user_id` filter for a scope. A superuser has none; a member sees only their own rows; an
/// admin their members' plus unattributed ones; an empty, non-super scope nothing (fail closed).
fn scope_filter(scope: &Scope) -> Option<Expr> {
    if scope.all {
        return None;
    }
    if scope.user_ids.is_empty() {
        return Some(lit(false));
    }
    let ids = scope.user_ids.iter().map(|u| lit(u.to_string())).collect();
    let theirs = col("user_id").in_list(ids, false);
    Some(if scope.unattributed {
        theirs.or(col("user_id").is_null())
    } else {
        theirs
    })
}

/// Whether evaluating `filter` can never raise an error, whatever the row holds: comparisons of
/// plain columns and literals, and `AND`/`OR`/`NOT` of those. Casts, arithmetic and functions can.
fn cannot_fail(filter: &Expr) -> bool {
    match filter {
        Expr::Column(_) | Expr::Literal(..) => true,
        Expr::Not(e) | Expr::IsNull(e) | Expr::IsNotNull(e) => cannot_fail(e),
        Expr::BinaryExpr(b) => {
            matches!(
                b.op,
                Operator::And
                    | Operator::Or
                    | Operator::Eq
                    | Operator::NotEq
                    | Operator::Lt
                    | Operator::LtEq
                    | Operator::Gt
                    | Operator::GtEq
            ) && cannot_fail(&b.left)
                && cannot_fail(&b.right)
        }
        Expr::Between(b) => cannot_fail(&b.expr) && cannot_fail(&b.low) && cannot_fail(&b.high),
        Expr::InList(l) => cannot_fail(&l.expr) && l.list.iter().all(cannot_fail),
        // A bad pattern fails whatever the rows hold, but only when it is not one of them.
        Expr::Like(l) => cannot_fail(&l.expr) && matches!(*l.pattern, Expr::Literal(..)),
        _ => false,
    }
}

#[async_trait]
impl TableProvider for ScopedTable {
    fn schema(&self) -> SchemaRef {
        self.dataset.schema()
    }

    fn table_type(&self) -> TableType {
        self.dataset.table_type()
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> Result<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|filter| {
                if self.scope.is_none() || cannot_fail(filter) {
                    TableProviderFilterPushDown::Exact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let filters: Vec<Expr> = self.scope.iter().chain(filters).cloned().collect();
        self.dataset.scan(state, projection, &filters, limit).await
    }
}

#[cfg(test)]
mod tests {
    use datafusion::arrow::datatypes::DataType;
    use datafusion::logical_expr::{cast, when};
    use uuid::Uuid;

    use super::*;

    #[test]
    fn the_scope_filter_fails_closed_and_names_only_the_members() {
        assert_eq!(scope_filter(&Scope::superuser()), None);
        let nobody = Scope {
            user_ids: Vec::new(),
            all: false,
            unattributed: false,
        };
        assert_eq!(scope_filter(&nobody), Some(lit(false)));
        let id = Uuid::from_u128(1);
        let own = col("user_id").in_list(vec![lit(id.to_string())], false);
        assert_eq!(scope_filter(&Scope::member(id)), Some(own.clone()));
        assert_eq!(
            scope_filter(&Scope::members(vec![id])),
            Some(own.or(col("user_id").is_null()))
        );
    }

    #[test]
    fn only_filters_that_cannot_fail_reach_the_scan() {
        let name = || col("agent_name");
        for safe in [
            name().eq(lit("a")),
            name().in_list(vec![lit("a"), lit("b")], true),
            name().like(lit("a%")),
            name().is_not_null().and(!name().eq(lit("a"))),
            col("cost_usd").between(lit(1.0), lit(2.0)),
        ] {
            assert!(cannot_fail(&safe), "{safe}");
        }
        let zero = when(name().eq(lit("a")), lit(0)).otherwise(lit(1)).unwrap();
        for unsafe_ in [
            cast(name(), DataType::Int32).eq(lit(1)),
            (lit(1) / col("tokens")).eq(lit(1)),
            (lit(1) / zero).eq(lit(1)),
            name().like(col("model")),
            // Nested where the rest is fine.
            name()
                .eq(lit("a"))
                .or(!cast(name(), DataType::Int32).is_null()),
            name().in_list(vec![cast(col("tokens"), DataType::Utf8)], false),
        ] {
            assert!(!cannot_fail(&unsafe_), "{unsafe_}");
        }
    }
}
