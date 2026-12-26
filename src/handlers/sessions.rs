use crate::client::Session;
use crate::error::PluginResult;
use crate::models::{ServerSession, ServerSessionWait, ServerSessionWaitsResult};
use std::collections::{HashMap, HashSet};

const LIST_SESSIONS_SQL: &str = "\
SELECT \
    C.APPLICATION_HANDLE, \
    COALESCE(NULLIF(TRIM(C.SESSION_AUTH_ID), ''), TRIM(C.SYSTEM_AUTH_ID), '') AS SESSION_USER, \
    COALESCE( \
        NULLIF(TRIM(C.CLIENT_HOSTNAME), ''), \
        NULLIF(TRIM(C.CLIENT_IPADDR), ''), \
        NULLIF(TRIM(C.CLIENT_WRKSTNNAME), '') \
    ) AS CLIENT_HOST, \
    TRIM(CURRENT SERVER) AS DB_NAME, \
    TRIM(A.ACTIVITY_TYPE) AS ACTIVITY_TYPE, \
    TRIM(A.ACTIVITY_STATE) AS ACTIVITY_STATE, \
    COALESCE( \
        BIGINT(TIMESTAMPDIFF(2, CHAR(CURRENT TIMESTAMP - A.LOCAL_START_TIME))) * 1000, \
        A.TOTAL_ACT_TIME \
    ) AS DURATION_MS, \
    A.STMT_TEXT, \
    CASE WHEN C.APPLICATION_HANDLE = MON_GET_APPLICATION_HANDLE() THEN 1 ELSE 0 END AS IS_CURRENT \
FROM TABLE(MON_GET_CONNECTION(NULL, -2)) AS C \
LEFT JOIN TABLE(MON_GET_ACTIVITY(NULL, -2)) AS A \
    ON A.APPLICATION_HANDLE = C.APPLICATION_HANDLE \
    AND A.MEMBER = C.MEMBER \
WHERE C.APPLICATION_HANDLE IS NOT NULL \
WITH UR";

const LIST_WAITS_SQL: &str = "\
SELECT \
    REQ_APPLICATION_HANDLE, \
    HLD_APPLICATION_HANDLE \
FROM TABLE(MON_GET_APPL_LOCKWAIT(NULL, -2)) \
WHERE REQ_APPLICATION_HANDLE IS NOT NULL \
  AND HLD_APPLICATION_HANDLE IS NOT NULL \
  AND REQ_APPLICATION_HANDLE <> HLD_APPLICATION_HANDLE \
  AND MON_GET_APPLICATION_HANDLE() NOT IN (REQ_APPLICATION_HANDLE, HLD_APPLICATION_HANDLE) \
WITH UR";

/// Validates a Db2 `APPLICATION_HANDLE` string strictly before opening a
/// connection. Db2 application handles are positive `BIGINT` values.
pub fn parse_application_handle(raw: &str) -> Result<u64, String> {
    if raw.is_empty()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(format!(
            "Invalid Db2 session_id '{raw}': expected a positive integer application handle"
        ));
    }
    let handle = raw.parse::<u64>().map_err(|_| {
        format!("Invalid Db2 session_id '{raw}': expected a positive integer application handle")
    })?;
    if handle == 0 || handle > i64::MAX as u64 {
        return Err(format!(
            "Invalid Db2 session_id '{raw}': expected a positive integer application handle"
        ));
    }
    Ok(handle)
}

pub fn build_force_application_sql(handle: u64) -> String {
    format!("CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION ({handle})')")
}

fn cell(row: &[Option<String>], index: usize) -> Option<&str> {
    row.get(index).and_then(|value| value.as_deref())
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

fn parse_non_negative_u64(value: Option<&str>) -> Option<u64> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .and_then(|text| text.parse::<i64>().ok())
        .and_then(|n| u64::try_from(n).ok())
}

fn is_idle_activity(activity_state: Option<&str>, stmt_text: Option<&str>) -> bool {
    match activity_state.map(str::trim) {
        None | Some("") => stmt_text.map(str::trim).is_none_or(str::is_empty),
        Some(state) => state.eq_ignore_ascii_case("IDLE"),
    }
}

/// Converts rows from [`LIST_SESSIONS_SQL`] into deduplicated [`ServerSession`]
/// entries sorted by application handle. A connection with multiple rows in
/// `MON_GET_ACTIVITY` collapses to one entry, preferring an active activity
/// over an idle one.
pub fn parse_session_rows(rows: &[Vec<Option<String>>]) -> Vec<ServerSession> {
    let mut by_handle: HashMap<u64, ServerSession> = HashMap::new();

    for row in rows {
        let Some(raw_id) = non_empty(cell(row, 0)) else {
            continue;
        };
        let Ok(handle) = parse_application_handle(&raw_id) else {
            continue;
        };
        let id = handle.to_string();

        let user = non_empty(cell(row, 1)).unwrap_or_default();
        let host = non_empty(cell(row, 2));
        let database = non_empty(cell(row, 3));
        let raw_activity_type = cell(row, 4);
        let raw_activity_state = cell(row, 5);
        let raw_duration = cell(row, 6);
        let raw_stmt_text = cell(row, 7);
        let is_current = cell(row, 8).map(str::trim) == Some("1");

        let idle = is_idle_activity(raw_activity_state, raw_stmt_text);
        let (command, state, duration_ms, query) = if idle {
            (None, Some("idle".to_string()), None, None)
        } else {
            let state = non_empty(raw_activity_state)
                .map(|s| s.to_ascii_lowercase())
                .or_else(|| Some("executing".to_string()));
            (
                non_empty(raw_activity_type),
                state,
                parse_non_negative_u64(raw_duration),
                non_empty(raw_stmt_text),
            )
        };

        let candidate = ServerSession {
            id,
            user,
            host,
            database,
            command,
            state,
            duration_ms,
            query,
            is_current,
        };

        if let Some(existing) = by_handle.get_mut(&handle) {
            let existing_idle = existing.command.is_none() && existing.query.is_none();
            if existing_idle && !idle {
                *existing = candidate;
            }
        } else {
            by_handle.insert(handle, candidate);
        }
    }

    let mut handles: Vec<u64> = by_handle.keys().copied().collect();
    handles.sort_unstable();
    handles
        .into_iter()
        .filter_map(|handle| by_handle.remove(&handle))
        .collect()
}

pub fn parse_wait_rows(rows: &[Vec<Option<String>>]) -> Vec<ServerSessionWait> {
    let mut seen: HashSet<(u64, u64)> = HashSet::new();

    for row in rows {
        let Some(raw_waiting) = non_empty(cell(row, 0)) else {
            continue;
        };
        let Some(raw_blocking) = non_empty(cell(row, 1)) else {
            continue;
        };
        let (Ok(waiting_handle), Ok(blocking_handle)) = (
            parse_application_handle(&raw_waiting),
            parse_application_handle(&raw_blocking),
        ) else {
            continue;
        };
        if waiting_handle == blocking_handle {
            continue;
        }
        seen.insert((waiting_handle, blocking_handle));
    }

    let mut edges: Vec<(u64, u64)> = seen.into_iter().collect();
    edges.sort_unstable();
    edges
        .into_iter()
        .map(|(waiting, blocking)| ServerSessionWait {
            waiting_session_id: waiting.to_string(),
            blocking_session_id: blocking.to_string(),
        })
        .collect()
}

pub fn classify_waits_error(error: &str) -> ServerSessionWaitsResult {
    let upper = error.to_ascii_uppercase();
    if upper.contains("SQL0551")
        || upper.contains("SQL0552")
        || upper.contains("SQLCODE=-551")
        || upper.contains("SQLCODE=-552")
        || upper.contains("SQLSTATE=42501")
        || upper.contains("SQLSTATE=42502")
        || upper.contains("DOES NOT HAVE THE REQUIRED AUTHORIZATION")
        || upper.contains("NOT AUTHORIZED")
    {
        return ServerSessionWaitsResult::insufficient_privileges(Some(error.to_string()));
    }

    if upper.contains("SQL0204")
        || upper.contains("SQL0440")
        || upper.contains("SQLCODE=-204")
        || upper.contains("SQLCODE=-440")
        || upper.contains("SQLSTATE=42704")
        || upper.contains("SQLSTATE=42884")
    {
        return ServerSessionWaitsResult::unsupported();
    }

    ServerSessionWaitsResult::unavailable(Some(error.to_string()))
}

pub fn list_server_sessions(session: &Session) -> PluginResult<Vec<ServerSession>> {
    let result = session.query(LIST_SESSIONS_SQL)?;
    Ok(parse_session_rows(&result.rows))
}

pub fn terminate_server_session(session: &Session, handle: u64) -> PluginResult<()> {
    let sql = build_force_application_sql(handle);
    session.execute(&sql)?;
    Ok(())
}

pub fn list_server_session_waits(session: &Session) -> ServerSessionWaitsResult {
    match session.query(LIST_WAITS_SQL) {
        Ok(result) => ServerSessionWaitsResult::available(parse_wait_rows(&result.rows)),
        Err(error) => classify_waits_error(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_force_application_sql, classify_waits_error, parse_application_handle,
        parse_session_rows, parse_wait_rows, LIST_SESSIONS_SQL, LIST_WAITS_SQL,
    };
    use crate::models::{BlockingWaitsStatus, ServerSession, ServerSessionWait};

    fn row(values: &[Option<&str>]) -> Vec<Option<String>> {
        values
            .iter()
            .map(|value| value.map(ToString::to_string))
            .collect()
    }

    #[test]
    fn validates_application_handles_strictly() {
        assert_eq!(parse_application_handle("1"), Ok(1));
        assert_eq!(parse_application_handle("42"), Ok(42));
        assert_eq!(
            parse_application_handle("9223372036854775807"),
            Ok(i64::MAX as u64)
        );

        for invalid in [
            "",
            "0",
            "01",
            "-1",
            "+1",
            " 42",
            "42 ",
            "42; DROP TABLE t",
            "abc",
            "9223372036854775808",
        ] {
            assert!(
                parse_application_handle(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn sql_uses_valid_luw_columns_and_excludes_observer_from_waits() {
        assert!(!LIST_SESSIONS_SQL.contains("CLIENT_NNAME"));
        assert!(LIST_SESSIONS_SQL.contains("CLIENT_IPADDR"));
        assert!(LIST_SESSIONS_SQL.contains("CLIENT_WRKSTNNAME"));
        assert!(!LIST_SESSIONS_SQL.contains("ORDER BY"));
        assert!(LIST_WAITS_SQL.contains("MON_GET_APPLICATION_HANDLE()"));
    }

    #[test]
    fn builds_force_application_statement() {
        assert_eq!(
            build_force_application_sql(123),
            "CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (123)')"
        );
    }

    #[test]
    fn parses_active_and_idle_sessions_sorted_by_handle() {
        let rows = vec![
            // Out of order active connection with two activity rows
            row(&[
                Some("42"),
                Some("ALICE"),
                Some("10.0.0.5"),
                Some("SAMPLE"),
                None,
                Some("IDLE"),
                None,
                None,
                Some("1"),
            ]),
            row(&[
                Some("42"),
                Some("ALICE"),
                Some("10.0.0.5"),
                Some("SAMPLE"),
                Some("READ_DML"),
                Some("EXECUTING"),
                Some("1250"),
                Some("SELECT * FROM ORDERS"),
                Some("1"),
            ]),
            // Idle connection: must have command=None, query=None, duration_ms=None
            row(&[
                Some("10"),
                Some("DB2INST1"),
                Some("app-1.internal"),
                Some("SAMPLE"),
                None,
                None,
                None,
                None,
                Some("0"),
            ]),
            // Connection with IDLE activity row and leftover statement text
            row(&[
                Some("11"),
                Some("DB2INST1"),
                None,
                Some("SAMPLE"),
                Some("READ_DML"),
                Some("IDLE"),
                Some("5"),
                Some("SELECT 1 FROM SYSIBM.SYSDUMMY1"),
                Some("0"),
            ]),
        ];

        let sessions = parse_session_rows(&rows);
        assert_eq!(
            sessions,
            vec![
                ServerSession {
                    id: "10".to_string(),
                    user: "DB2INST1".to_string(),
                    host: Some("app-1.internal".to_string()),
                    database: Some("SAMPLE".to_string()),
                    command: None,
                    state: Some("idle".to_string()),
                    duration_ms: None,
                    query: None,
                    is_current: false,
                },
                ServerSession {
                    id: "11".to_string(),
                    user: "DB2INST1".to_string(),
                    host: None,
                    database: Some("SAMPLE".to_string()),
                    command: None,
                    state: Some("idle".to_string()),
                    duration_ms: None,
                    query: None,
                    is_current: false,
                },
                ServerSession {
                    id: "42".to_string(),
                    user: "ALICE".to_string(),
                    host: Some("10.0.0.5".to_string()),
                    database: Some("SAMPLE".to_string()),
                    command: Some("READ_DML".to_string()),
                    state: Some("executing".to_string()),
                    duration_ms: Some(1250),
                    query: Some("SELECT * FROM ORDERS".to_string()),
                    is_current: true,
                },
            ]
        );
    }

    #[test]
    fn parses_and_deduplicates_wait_edges() {
        let rows = vec![
            row(&[Some("20"), Some("10")]),
            row(&[Some("20"), Some("10")]),
            row(&[Some("30"), Some("30")]),
            row(&[Some("bad"), Some("10")]),
            row(&[Some("21"), Some("20")]),
        ];

        assert_eq!(
            parse_wait_rows(&rows),
            vec![
                ServerSessionWait {
                    waiting_session_id: "20".to_string(),
                    blocking_session_id: "10".to_string(),
                },
                ServerSessionWait {
                    waiting_session_id: "21".to_string(),
                    blocking_session_id: "20".to_string(),
                },
            ]
        );
    }

    #[test]
    fn classifies_waits_errors() {
        let priv_err = classify_waits_error(
            "[IBM][CLI Driver][DB2/LINUXX8664] SQL0551N The statement failed because the authorization ID does not have the required authorization. SQLSTATE=42501",
        );
        assert_eq!(priv_err.status, BlockingWaitsStatus::InsufficientPrivileges);
        assert!(priv_err.waits.is_empty());

        let unsup_err = classify_waits_error(
            "[IBM][CLI Driver][DB2] SQL0204N \"MON_GET_APPL_LOCKWAIT\" is an undefined name. SQLSTATE=42704",
        );
        assert_eq!(unsup_err.status, BlockingWaitsStatus::Unsupported);

        let ibmi_unsup = classify_waits_error(
            "[IBM][System i Access ODBC Driver] SQL0204 MON_GET_APPL_LOCKWAIT not found.",
        );
        assert_eq!(ibmi_unsup.status, BlockingWaitsStatus::Unsupported);

        let other_err = classify_waits_error("Temporary monitor timeout on port 42501");
        assert_eq!(other_err.status, BlockingWaitsStatus::Unavailable);
        assert_eq!(
            other_err.message.as_deref(),
            Some("Temporary monitor timeout on port 42501")
        );
    }
}
