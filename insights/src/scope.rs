//! Whose rows a caller may see (TECH-2026-050 §7), shared by both query tools.
//!
//! A [`Scope`] is resolved from the caller's identity by the adapter, never from the tool's
//! arguments or its SQL. Each engine applies it where the data is read: Postgres through the
//! session settings the `insights.*` views read, Lance through the scoped table it registers for
//! each dataset. Those are the guarantee: a query can only ever return rows inside its scope.
//!
//! On top of that, [`Scope::refuse_outside`] turns a `user_id` filter that names someone outside
//! the scope into a clear error (§5), instead of an empty result an agent would read as "they
//! spent nothing". It sees only plain `user_id = '<uuid>'` and `user_id IN ('<uuid>', …)` filters;
//! any other way of naming a user is still bounded by the engines.
//!
//! A planner's row estimate is worked out from every user's rows, whatever the scope, so only a
//! caller who sees every row is given one ([`Scope::visible_estimate`]).

use std::ops::ControlFlow;

use sqlparser::ast::{BinaryOperator, Expr, Statement, visit_expressions};
use uuid::Uuid;

use crate::result::{Plan, QueryError, code};

/// The column that says whose row it is, in every view and dataset that has one.
const USER_COLUMN: &str = "user_id";

/// Which users' rows the caller may see, resolved from identity (§7). The engines apply it as it
/// is and never widen it.
#[derive(Debug, Clone)]
pub struct Scope {
    pub user_ids: Vec<Uuid>,
    /// Every row (fleet); ignores `user_ids`.
    pub all: bool,
    /// Also rows with no `user_id` (admins only).
    pub unattributed: bool,
}

impl Scope {
    /// A normal user: only the rows they triggered.
    pub fn member(user_id: Uuid) -> Self {
        Self {
            user_ids: vec![user_id],
            all: false,
            unattributed: false,
        }
    }

    /// A superuser: every row, unattributed included.
    pub fn superuser() -> Self {
        Self {
            user_ids: Vec::new(),
            all: true,
            unattributed: true,
        }
    }

    /// Whether a user with this flag and role is a workspace admin (DECISIONS #46): a superuser
    /// or `role = 'admin'`. The one rule for every insights path, including the EE report tool.
    pub fn is_admin(is_superuser: bool, role: &str) -> bool {
        is_superuser || role == "admin"
    }

    /// The scope of signed-in user `user_id`, the one rule every adapter (MCP and REST) uses
    /// (INS-1): a workspace admin ([`Scope::is_admin`]) sees every user's rows (fleet), everyone
    /// else only the rows they triggered (NAS-2057: decided that admins see all). The flag and role
    /// are read from the `users` table on every call, never from client input, so a demotion takes
    /// effect at once.
    pub async fn for_user(db: &sqlx::PgPool, user_id: Uuid) -> Result<Self, sqlx::Error> {
        let (is_superuser, role, active): (bool, String, bool) = sqlx::query_as(
            "SELECT is_superuser, role::text, is_active AND deleted_at IS NULL \
             FROM users WHERE id = $1",
        )
        .bind(user_id)
        .fetch_one(db)
        .await?;
        // A deactivated or deleted admin whose token is still live gets no fleet view.
        Ok(if active && Self::is_admin(is_superuser, &role) {
            Self::superuser()
        } else {
            Self::member(user_id)
        })
    }

    /// An org admin: the given members, plus the unattributed rows admins may see.
    pub fn members(user_ids: Vec<Uuid>) -> Self {
        Self {
            user_ids,
            all: false,
            unattributed: true,
        }
    }

    pub(crate) fn user_ids_csv(&self) -> String {
        self.user_ids
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Refuse a query whose `user_id` filter names a user outside this scope (§5). `named` comes
    /// from [`named_user_ids`].
    pub(crate) fn refuse_outside(&self, named: &[Uuid]) -> Result<(), QueryError> {
        if self.all {
            return Ok(());
        }
        match named.iter().find(|id| !self.user_ids.contains(id)) {
            None => Ok(()),
            Some(id) => Err(QueryError::new(
                code::NOT_PERMITTED,
                format!(
                    "user_id {id} is outside the users your account can see; remove that filter \
                     (results already cover only the users you may see)"
                ),
            )),
        }
    }

    /// The part of a planner's estimate this caller may be told: all of it, or none. A filter on a
    /// value moves the estimate when anyone has such a row, so it would say what others have.
    pub(crate) fn visible_estimate(&self, plan: Plan) -> Plan {
        if self.all {
            return plan;
        }
        Plan {
            est_rows: None,
            est_cost: None,
        }
    }
}

/// The user ids a query names in `user_id = '<uuid>'` (either side) and `user_id IN (…)` filters,
/// wherever they appear. Qualified columns (`t.user_id`), casts (`'…'::uuid`, `uuid '…'`) and
/// parentheses are seen through. A literal that is not a UUID is skipped: it matches no row.
pub(crate) fn named_user_ids(statement: &Statement) -> Vec<Uuid> {
    let mut named = Vec::new();
    let _ = visit_expressions(statement, |expr| {
        match expr {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } => {
                if is_user_column(left) {
                    named.extend(uuid_literal(right));
                } else if is_user_column(right) {
                    named.extend(uuid_literal(left));
                }
            }
            Expr::InList {
                expr,
                list,
                negated: false,
            } if is_user_column(expr) => named.extend(list.iter().filter_map(uuid_literal)),
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    named.sort();
    named.dedup();
    named
}

fn is_user_column(expr: &Expr) -> bool {
    match unwrap(expr) {
        Expr::Identifier(ident) => ident.value.eq_ignore_ascii_case(USER_COLUMN),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .is_some_and(|ident| ident.value.eq_ignore_ascii_case(USER_COLUMN)),
        _ => false,
    }
}

fn uuid_literal(expr: &Expr) -> Option<Uuid> {
    let text = match unwrap(expr) {
        Expr::Value(value) => value.value.clone().into_string()?,
        Expr::TypedString(typed) => typed.value.value.clone().into_string()?,
        _ => return None,
    };
    Uuid::parse_str(text.trim()).ok()
}

/// Looks through parentheses and casts, on either side: `('…')::uuid`, `CAST(user_id AS text)`.
fn unwrap(mut expr: &Expr) -> &Expr {
    loop {
        expr = match expr {
            Expr::Nested(inner) => inner,
            Expr::Cast { expr: inner, .. } => inner,
            _ => return expr,
        };
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;

    const A: &str = "00000000-0000-0000-0000-00000000000a";
    const B: &str = "00000000-0000-0000-0000-00000000000b";

    fn named(sql: &str) -> Vec<Uuid> {
        let statement = Parser::parse_sql(&PostgreSqlDialect {}, sql)
            .unwrap()
            .remove(0);
        named_user_ids(&statement)
    }

    fn id(s: &str) -> Uuid {
        Uuid::parse_str(s).unwrap()
    }

    #[test]
    fn finds_equality_on_either_side_qualified_and_cast() {
        for sql in [
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id = '{A}'"),
            format!("SELECT 1 FROM insights.trace_usage WHERE '{A}' = user_id"),
            format!("SELECT 1 FROM insights.trace_usage t WHERE t.user_id = '{A}'::uuid"),
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id = CAST('{A}' AS uuid)"),
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id = uuid '{A}'"),
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id::text = ('{A}')"),
            format!("SELECT 1 FROM insights.trace_usage WHERE USER_ID = '{A}'"),
        ] {
            assert_eq!(named(&sql), vec![id(A)], "{sql}");
        }
    }

    #[test]
    fn finds_in_lists_subqueries_and_ctes() {
        assert_eq!(
            named(&format!(
                "SELECT 1 FROM insights.trace_usage WHERE user_id IN ('{A}', '{B}', '{A}')"
            )),
            vec![id(A), id(B)]
        );
        assert_eq!(
            named(&format!(
                "WITH x AS (SELECT * FROM insights.trace_usage WHERE user_id = '{B}') \
                 SELECT count(*) FROM x"
            )),
            vec![id(B)]
        );
    }

    #[test]
    fn ignores_exclusions_joins_and_non_uuids() {
        for sql in [
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id <> '{A}'"),
            format!("SELECT 1 FROM insights.trace_usage WHERE user_id NOT IN ('{A}')"),
            "SELECT 1 FROM insights.trace_usage WHERE user_id = 'bob'".to_string(),
            "SELECT 1 FROM insights.trace_usage a JOIN insights.flows b ON a.user_id = b.user_id"
                .to_string(),
            format!("SELECT 1 FROM insights.trace_usage WHERE agent_id = '{A}'"),
        ] {
            assert!(named(&sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_member_may_name_only_themselves() {
        let me = Scope::member(id(A));
        assert!(me.refuse_outside(&[]).is_ok());
        assert!(me.refuse_outside(&[id(A)]).is_ok());
        let err = me.refuse_outside(&[id(A), id(B)]).unwrap_err();
        assert_eq!(err.code, code::NOT_PERMITTED);
        assert!(err.message.contains(B), "{}", err.message);
    }

    #[test]
    fn fleet_may_name_anyone_and_a_member_list_only_its_own() {
        assert!(Scope::superuser().refuse_outside(&[id(A), id(B)]).is_ok());
        let team = Scope::members(vec![id(A)]);
        assert!(team.refuse_outside(&[id(A)]).is_ok());
        assert!(team.refuse_outside(&[id(B)]).is_err());
    }

    #[test]
    fn only_a_caller_who_sees_every_row_is_told_an_estimate() {
        let plan = Plan {
            est_rows: Some(12.0),
            est_cost: Some(3.5),
        };
        let nothing = Plan {
            est_rows: None,
            est_cost: None,
        };
        assert_eq!(Scope::superuser().visible_estimate(plan.clone()), plan);
        for scope in [Scope::member(id(A)), Scope::members(vec![id(A), id(B)])] {
            assert_eq!(scope.visible_estimate(plan.clone()), nothing);
        }
    }

    #[test]
    fn member_scope_lists_the_user() {
        let scope = Scope::member(id(A));
        assert_eq!(scope.user_ids_csv(), A);
        assert!(!scope.all && !scope.unattributed);
    }
}
