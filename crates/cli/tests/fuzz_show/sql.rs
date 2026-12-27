//! Secrets in SQL statements and in the replies of the three SQL servers.

use reproit_proxy::{Backend, encode_msg};
use reproit_record::{Body, Call, Effect, MssqlParam, PgStep, PgType, Reply};
use serde_json::{Value, json};

use crate::Case;
use crate::build::{self, EOF};
use crate::secret::Secret;

/// Expressions that read the column `{s}`, with the name that the server gives to a result
/// column without an alias.
const PG: [(&str, &str); 21] = [
    ("{s}", "{s}"),
    ("u.{s}", "{s}"),
    ("lower(u.{s})", "lower"),
    ("profile->>'{k}'", "?column?"),
    ("profile->'a'->>'{k}'", "?column?"),
    ("profile #>> '{a,{k}}'", "?column?"),
    ("jsonb_extract_path_text(profile, '{k}')", "jsonb_extract_path_text"),
    ("trim(BOTH FROM {s})", "btrim"),
    ("trim(LEADING 'x' FROM u.{s})", "ltrim"),
    ("substring({s} FROM 1)", "substring"),
    ("coalesce({s}, '')", "coalesce"),
    ("CASE WHEN id > 0 THEN {s} ELSE '' END", "case"),
    ("{s}::text", "{s}"),
    ("CAST(u.{s} AS text)", "{s}"),
    ("CAST(lower({s}) AS varchar(90))", "lower"),
    ("(SELECT k.{s} FROM k LIMIT 1)", "{s}"),
    ("max({s}) OVER (PARTITION BY id)", "max"),
    ("min({s}) FILTER (WHERE id > 1)", "min"),
    ("'x' || {s}", "?column?"),
    ("concat_ws(':', id, {s})", "concat_ws"),
    ("array_agg({s})", "array_agg"),
];
/// `MySQL` names a column by the text of its expression.
const MYSQL: [&str; 9] = [
    "{s}",
    "u.{s}",
    "`{s}`",
    "LOWER({s})",
    "profile->>'$.{s}'",
    "JSON_UNQUOTE(JSON_EXTRACT(profile, '$.a.{s}'))",
    "TRIM(BOTH ' ' FROM {s})",
    "IFNULL({s}, \"\")",
    "CONVERT({s}, CHAR)",
];
const MSSQL: [(&str, &str); 6] = [
    ("{s}", "{s}"),
    ("[u].[{s}]", "{s}"),
    ("ISNULL({s}, N'')", ""),
    ("CONVERT(varchar(90), {s})", ""),
    ("JSON_VALUE(profile, '$.{s}')", ""),
    ("SUBSTRING({s}, 1, 90)", ""),
];

/// One result column.
struct Column {
    sql: String,
    name: String,
    /// The table column, which `MySQL` also sends.
    origin: String,
    value: String,
    number: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Server {
    Postgres,
    Mysql,
    Mssql,
}

fn secret_column(case: &mut Case, server: Server, at: usize) -> (Column, Secret) {
    let (name, secret) = (case.name(), case.secret());
    let quoted = server == Server::Postgres && name.contains(char::is_uppercase);
    let column = if quoted { format!("\"{name}\"") } else { name.to_owned() };
    let fill = |text: &str| text.replace("{s}", &column).replace("{k}", name);
    let (expr, given) = match server {
        Server::Postgres => {
            let (expr, given) = *case.rng.pick(&PG);
            (fill(expr), given.replace("{s}", name))
        }
        Server::Mysql => {
            let expr = fill(case.rng.pick(&MYSQL));
            let given = expr.trim_start_matches("u.").trim_matches('`').to_owned();
            (expr, given)
        }
        Server::Mssql => {
            let (expr, given) = *case.rng.pick(&MSSQL);
            (fill(expr), given.replace("{s}", name))
        }
    };
    let plain = given == name;
    let alias = &format!("{}{at}", case.rng.pick(&["x", "note", "p_", "Val"]));
    let named = |sql: String| (sql, alias.clone());
    let (sql, name) = match (case.rng.below(7), server) {
        (0 | 1, _) => (expr, given),
        (2, Server::Mssql) => named(format!("{alias} = {expr}")),
        (3, Server::Mysql | Server::Mssql) => named(format!("{expr} AS '{alias}'")),
        (4, Server::Mysql) => named(format!("{expr} \"{alias}\"")),
        (4, Server::Mssql) => named(format!("{expr} AS [{alias}]")),
        (4, _) => named(format!("{expr} AS \"{alias}\"")),
        (5, _) => (format!("{expr} {alias}"), folded(server, alias)),
        _ => (format!("{expr} AS {alias}"), folded(server, alias)),
    };
    let number = secret.is_number() && secret.text.len() < 9 && case.rng.chance(60);
    let origin = if plain { column } else { String::new() };
    (Column { sql, name, origin, value: secret.text.clone(), number }, secret)
}

/// Postgres folds a name without quotes to lower case.
fn folded(server: Server, name: &str) -> String {
    if server == Server::Postgres { name.to_lowercase() } else { name.to_owned() }
}

fn columns(case: &mut Case, server: Server) -> (Vec<Column>, Vec<Secret>) {
    let mut found = Vec::new();
    let mut out: Vec<Column> = (0..case.rng.between(1, 3))
        .map(|at| {
            let (column, secret) = secret_column(case, server, at);
            // A column without a name is masked, but it is not sure that it holds the secret.
            if !matches!(column.name.as_str(), "" | "?column?") {
                found.push(secret);
            }
            column
        })
        .collect();
    let value = case.neutral();
    out.push(Column {
        sql: "bio".into(),
        name: "bio".into(),
        origin: "bio".into(),
        value,
        number: false,
    });
    case.rng.shuffle(&mut out);
    (out, found)
}

/// A select, or a write that returns rows, for `columns`. `star` puts `*` first, and the reply
/// then has an `id` before them.
fn select(case: &mut Case, server: Server, columns: &mut Vec<Column>) -> String {
    case.sure = true;
    let list: Vec<&str> = columns.iter().map(|c| c.sql.as_str()).collect();
    let list = list.join(", ");
    let star = |columns: &mut Vec<Column>| {
        let (sql, value) = (String::new(), "7".to_owned());
        columns
            .insert(0, Column { sql, name: "id".into(), origin: "id".into(), value, number: true });
    };
    let postgres = server == Server::Postgres;
    let aliased = |columns: &mut Vec<Column>, name: &str| {
        let list = columns.iter_mut().enumerate().map(|(at, column)| {
            (column.name, column.origin) = (format!("{name}{at}"), String::new());
            format!("{} AS {name}{at}", without_alias(&column.sql))
        });
        list.collect::<Vec<_>>().join(", ")
    };
    let views = server == Server::Mysql && columns.iter().all(|c| !c.origin.is_empty());
    let sql = match case.rng.below(12) {
        // Only the reply names the table column.
        7 | 11 if views => {
            for (at, column) in columns.iter_mut().enumerate() {
                column.name = format!("v{at}");
            }
            "SELECT * FROM v".to_owned()
        }
        8 => {
            let inner = aliased(columns, "a");
            let outer: Vec<String> =
                (0..columns.len()).map(|at| format!("t.a{at} AS b{at}")).collect();
            for column in columns.iter_mut() {
                column.name.replace_range(..1, "b");
            }
            format!("SELECT {} FROM (SELECT {inner} FROM u) AS t", outer.join(", "))
        }
        9 => format!("SELECT * FROM (SELECT {} FROM u WHERE id = 1) t", aliased(columns, "c")),
        10 => {
            // The first part names the columns, and the second one has the secrets.
            aliased(columns, "d");
            let first: Vec<String> = (0..columns.len()).map(|at| format!("'' AS d{at}")).collect();
            case.sure = false;
            let list: Vec<&str> = columns.iter().map(|c| without_alias(&c.sql)).collect();
            format!("SELECT {} UNION ALL SELECT {} FROM u", first.join(", "), list.join(", "))
        }
        0 => {
            star(columns);
            format!("SELECT *, {list} FROM u")
        }
        1 if postgres => {
            format!("INSERT INTO u (bio) VALUES ('keep') RETURNING {list}")
        }
        2 if postgres => format!("UPDATE u SET n = n + 1 WHERE id = 1 RETURNING {list}"),
        3 if server != Server::Mssql => {
            format!("WITH t AS (SELECT {list} FROM u WHERE id > 1) SELECT * FROM t")
        }
        4 if server == Server::Mssql => format!("SELECT TOP 5 {list} FROM [u] ORDER BY id"),
        5 => format!("SELECT DISTINCT {list} FROM u JOIN k ON k.id = u.id WHERE u.id IN (1, 2)"),
        6 => format!("/* a */ select {list} from u -- b\n where id = 1"),
        _ => format!("SELECT {list} FROM u WHERE id = 1 LIMIT 5"),
    };
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    let row: Vec<&str> = columns.iter().map(|c| c.value.as_str()).collect();
    case.selects.push((sql.clone(), json!({"columns": names, "rows": [row]})));
    sql
}

/// The expression of a list entry. Each alias of `secret_column` ends with the place of its column.
fn without_alias(sql: &str) -> &str {
    let sql = sql.split_once(" = ").map_or(sql, |(_, expr)| expr);
    let alias = |word: &str| {
        let word = word.trim_matches(['"', '\'', '[', ']']);
        ["x", "note", "p_", "Val"].iter().any(|name| {
            word.strip_prefix(name)
                .is_some_and(|at| at.len() == 1 && at.as_bytes()[0].is_ascii_digit())
        })
    };
    match sql.rsplit_once(' ') {
        Some((expr, word)) if alias(word) => expr.strip_suffix(" AS").unwrap_or(expr),
        _ => sql,
    }
}

/// `text` as a literal of `server`.
fn literal(server: Server, text: &str) -> String {
    let text = text.replace('\'', "''");
    match server {
        Server::Mysql => format!("'{}'", text.replace('\\', "\\\\")),
        Server::Mssql => format!("N'{text}'"),
        Server::Postgres => format!("'{text}'"),
    }
}

/// A statement that sends a secret, as a parameter (`mark`) or a literal, and an error that
/// quotes it.
fn write(case: &mut Case, server: Server) -> (String, Option<String>, String, Option<String>) {
    let (name, secret) = (case.name(), case.secret());
    let mark = match server {
        Server::Postgres => "$1",
        Server::Mysql => "?",
        Server::Mssql => "@P1",
    };
    let (text, param) = match case.rng.chance(50) {
        true => (mark.to_owned(), Some(secret.text.clone())),
        false if secret.is_number() => (secret.text.clone(), None),
        false => (literal(server, &secret.text), None),
    };
    let json =
        json!({name: secret.text.parse::<u32>().map_or(secret.text.clone().into(), Value::from)});
    let sql = match (case.rng.below(8), server) {
        (6, _) if param.is_none() => {
            format!("SELECT id FROM u WHERE d @> {}", literal(server, &json.to_string()))
        }
        (7, Server::Postgres) if param.is_none() => {
            format!("UPDATE u SET {name} = $a${}$a$ WHERE id = 7", secret.text)
        }
        (0, _) => format!("SELECT id FROM u WHERE {name} = {text}"),
        (1, _) => format!("UPDATE u SET {name} = {text}, n = 1 WHERE id = 7"),
        (2, Server::Postgres) => format!("SELECT id FROM u WHERE d->>'{name}' = {text}"),
        (3, Server::Postgres) => format!("ALTER ROLE app PASSWORD {text}"),
        (3, Server::Mysql) => format!("ALTER USER app IDENTIFIED BY {text}"),
        _ => format!("INSERT INTO u (id, {name}) VALUES (7, {text})"),
    };
    let value = &secret.text;
    let (message, detail) = match (server, case.rng.below(4)) {
        (Server::Postgres, 0) => (
            format!("duplicate key value violates unique constraint \"u_{name}_key\""),
            Some(format!("Key ({name})=({value}) already exists.")),
        ),
        (Server::Postgres, 1) => (
            "null value in column \"n\" of relation \"u\" violates not-null constraint".into(),
            Some(format!("Failing row contains (7, {value}, null).")),
        ),
        (Server::Postgres, 2) => {
            (format!("value \"{value}\" is out of range for type integer"), None)
        }
        (Server::Postgres, _) => (format!("invalid input syntax for type uuid: \"{value}\""), None),
        (Server::Mysql, 0 | 1) => (format!("Duplicate entry '{value}' for key 'u.{name}'"), None),
        (Server::Mysql, _) => {
            (format!("Incorrect integer value: '{value}' for column 'n' at row 1"), None)
        }
        (Server::Mssql, 0 | 1) => (
            format!(
                "Violation of UNIQUE KEY constraint 'UQ_u'. Cannot insert duplicate key in \
                 object 'dbo.u'. The duplicate key value is ({value})."
            ),
            None,
        ),
        (Server::Mssql, _) => (
            format!(
                "Conversion failed when converting the nvarchar value '{value}' to data type int."
            ),
            None,
        ),
    };
    (sql, param, message, detail)
}

pub fn postgres(case: &mut Case) -> Effect {
    if case.rng.chance(35) {
        let (sql, param, message, detail) = write(case, Server::Postgres);
        let detail = detail.map_or(String::new(), |detail| format!("D{detail}\0"));
        let body = format!("SERROR\0C23505\0M{message}\0{detail}\0");
        let params: Vec<&str> = param.iter().map(String::as_str).collect();
        return build::pg(&sql, &params, &encode_msg(b'E', body.as_bytes()));
    }
    let (mut columns, found) = columns(case, Server::Postgres);
    let sql = select(case, Server::Postgres, &mut columns);
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let types: Vec<PgType> =
        columns.iter().map(|c| if c.number { PgType::Int4 } else { PgType::Text }).collect();
    let binary = case.rng.chance(40);
    let cells: Vec<Option<Vec<u8>>> = columns
        .iter()
        .map(|c| match c.value.parse::<i32>() {
            Ok(number) if binary && c.number => Some(number.to_be_bytes().to_vec()),
            _ => Some(c.value.clone().into_bytes()),
        })
        .collect();
    let mut wire = Backend::typed_row_description(&names, &types, &[binary]);
    // A driver that prepared the statement before gets rows without their names.
    if case.rng.chance(10) && !binary {
        wire.clear();
    } else if case.sure {
        case.named.extend(found);
    }
    wire.extend(Backend::data_row(&cells));
    wire.extend(Backend::command_complete("SELECT 1"));
    let step = PgStep { sql, params: vec![], execute: true, ..PgStep::default() };
    Effect::new(
        Call::Postgres { steps: vec![step] },
        Reply::Postgres { wire: Body::from_bytes(&wire) },
    )
}

fn lenenc(text: &str) -> Vec<u8> {
    let len = u16::try_from(text.len()).unwrap().to_le_bytes();
    [&[0xFC][..], &len, text.as_bytes()].concat()
}

pub fn mysql(case: &mut Case) -> Effect {
    if case.rng.chance(35) {
        let (sql, param, message, _) = write(case, Server::Mysql);
        let error = [&[0xFF, 0x26, 4][..], b"#23000", message.as_bytes()].concat();
        let mut effect = build::mysql(&sql, &[error]);
        if let Call::Mysql { params, .. } = &mut effect.call {
            *params = param.map(|text| Some(Body::Text(text))).into_iter().collect();
        }
        return effect;
    }
    let (mut columns, found) = columns(case, Server::Mysql);
    let sql = select(case, Server::Mysql, &mut columns);
    if case.sure {
        case.named.extend(found);
    }
    let mut packets = vec![vec![u8::try_from(columns.len()).unwrap()]];
    let kind = |c: &Column| if c.number { 0x03 } else { 0xFD };
    packets.extend(columns.iter().map(|c| build::mysql_column(&c.name, &c.origin, kind(c))));
    packets.push(EOF.to_vec());
    let binary = case.rng.chance(50);
    let mut row = if binary { vec![0; 1 + (columns.len() + 9) / 8] } else { Vec::new() };
    for c in &columns {
        match c.value.parse::<i32>() {
            Ok(number) if binary && c.number => row.extend(number.to_le_bytes()),
            _ => row.extend(lenenc(&c.value)),
        }
    }
    packets.extend([row, EOF.to_vec()]);
    build::mysql(&sql, &packets)
}

pub fn mssql(case: &mut Case) -> Effect {
    if case.rng.chance(35) {
        let (sql, param, message, _) = write(case, Server::Mssql);
        let answer = json!({"error": {"number": 2627, "message": message}});
        let mut effect = build::mssql(&sql, &answer);
        if let (Call::Mssql { params, .. }, Some(text)) = (&mut effect.call, param) {
            let type_info = Body::from_bytes(&[0, 0xE7, 0x40, 0x1F, 0, 0, 0, 0, 0]);
            let value = Some(Body::Text(text));
            params.push(MssqlParam { name: "@P1".into(), type_info, value });
        }
        return effect;
    }
    let (mut columns, found) = columns(case, Server::Mssql);
    let sql = select(case, Server::Mssql, &mut columns);
    if case.sure {
        case.named.extend(found);
    }
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    let cell = |c: &Column| match c.value.parse::<i32>() {
        Ok(number) if c.number => Value::from(number),
        _ => c.value.clone().into(),
    };
    let row: Vec<Value> = columns.iter().map(cell).collect();
    build::mssql(&sql, &json!({"columns": names, "rows": [row]}))
}
