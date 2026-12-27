//! SQL built from known segments, so that what must stay and what must go comes from the
//! generator and not from a second scanner.

use reproit_proxy::is_session_sql;
use reproit_proxy::mssql_codec::{RPC, SQL_BATCH};
use reproit_proxy::mssql_request::{parse_request, strip_mssql_tag};
use reproit_proxy::{
    FrontendMsg, TripCall, encode_msg, parse_frontend, pg_frame, placeholder_count, strip_sql_tag,
    strip_tag,
};
use reproit_record::{Call, OpId};

use crate::dst::Rng;

/// The text of a tag, which is data in a literal or in a comment of the app.
const DECOY: &str = "/*reproit:deadbeef*/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Mysql,
    Mssql,
}

/// One token or comment, with the `?` placeholders that MySQL sees in it.
struct Segment {
    text: String,
    placeholders: u16,
    /// Every server reads it in the same way, so the scan must go on after it.
    plain: bool,
}

pub struct Query {
    pub sql: String,
    /// `sql` without the tag, and the tag.
    pub stripped: String,
    pub tag: Option<OpId>,
    pub placeholders: u16,
    /// The tag comes first, or only after segments that every server reads in the same way.
    must_strip: bool,
}

/// Text that ends a literal or a comment early in a scanner with a mistake.
fn noise(rng: &mut Rng, but: &[&str]) -> String {
    let pieces = [
        DECOY, DECOY, "a", " ", "é", "漢", "🦀", "\0", "\n", "\r", "'", "\"", "`", "[", "]", "$",
        "$$", "$t$", "?", "--", "-- ", "/*", "*/", "#", "\\", ";", "@", "=", "it's",
    ];
    let count = rng.between(0, 6);
    let picked = (0..count).map(|_| *rng.pick(&pieces));
    picked.filter(|piece| !but.iter().any(|part| piece.contains(part))).collect()
}

/// Text in `open` and `close`, with each `close` inside it doubled and no backslash.
fn doubled(rng: &mut Rng, open: &str, close: &str) -> String {
    let text = noise(rng, &["\\"]).replace(close, &close.repeat(2));
    format!("{open}{text}{close}")
}

fn dollar_quoted(rng: &mut Rng) -> String {
    let mark = *rng.pick(&["$$", "$t$", "$body_1$", "$é$"]);
    let mut text = noise(rng, &[]);
    if format!("{text}{mark}").find(mark) != Some(text.len()) {
        text = text.replace('$', "S");
    }
    format!("{mark}{text}{mark}")
}

/// A `--` comment with its end. Postgres ends it at a lone CR too, and only MySQL needs a space.
fn line_comment(rng: &mut Rng, dialect: Dialect) -> String {
    let text = noise(rng, if dialect == Dialect::Mysql { &["\n"] } else { &["\n", "\r"] });
    let ends: &[&str] =
        if dialect == Dialect::Postgres { &["\n", "\r\n", "\r"] } else { &["\n", "\r\n"] };
    let space = if dialect == Dialect::Mysql || rng.chance(70) { " " } else { "" };
    format!("--{space}{text}{}", rng.pick(ends))
}

/// A `/* */` comment of the app. Postgres and SQL Server nest comments, and MySQL does not.
fn block_comment(rng: &mut Rng, dialect: Dialect) -> String {
    let start = *rng.pick(&["note ", "My ", "/", "*", ""]);
    let text = format!("{start}{}", noise(rng, &["*/", "/*", "/"]));
    match dialect {
        Dialect::Mysql => format!("/*{text}{}*/", rng.pick(&["", " /* ", " /*reproit:deadbeef"])),
        _ => format!("/*{text}{}*/", rng.pick(&["", " /**/ ", " /*reproit:deadbeef*/ "])),
    }
}

/// A segment that some servers read in another way, so that the scan may stop there.
fn odd_segment(rng: &mut Rng, dialect: Dialect) -> (String, u16) {
    let kind = rng.below(5);
    let escaped = |rng: &mut Rng| {
        noise(rng, &[])
            .replace('\\', "\\\\")
            .replace('\'', if rng.chance(50) { "\\'" } else { "''" })
    };
    let text = match (kind, dialect) {
        (0, _) => block_comment(rng, dialect),
        (1, _) => line_comment(rng, dialect),
        (2, Dialect::Mysql) => format!("'{}'", escaped(rng)),
        (2, Dialect::Postgres) => format!("E'{}'", escaped(rng)),
        // The backslash is plain text in standard SQL, so this literal ends here.
        (2 | 3, Dialect::Mssql) | (4, Dialect::Postgres) if rng.chance(50) => {
            format!("'C:\\' {}", doubled(rng, "'", "'"))
        }
        // The server runs the text of this comment, so a literal in it hides a `*/`.
        (3, Dialect::Mysql) => {
            let start = *rng.pick(&["!", "!40101 ", "M!100100 "]);
            format!("/*{start}SET x = {} */", doubled(rng, "'", "'"))
        }
        // MySQL reads `--` with no space after it as two minus signs, also with this space.
        (_, Dialect::Mysql) => match rng.below(3) {
            0 => return ("5--?".to_owned(), 1),
            1 => format!("5--{}{}", rng.pick(&["", "\u{a0}"]), doubled(rng, "'", "'")),
            _ => format!("#{}\n", noise(rng, &["\n"])),
        },
        // Postgres ends the comment at the CR, and other servers at the LF in the literal.
        (3, Dialect::Postgres) => format!("-- x\r'\n{}'", noise(rng, &["'", "\\"])),
        (_, Dialect::Postgres) => "a #> b".to_owned(),
        (_, Dialect::Mssql) => "#temp".to_owned(),
    };
    (text, 0)
}

fn segment(rng: &mut Rng, dialect: Dialect) -> Segment {
    let plain = |text: String| Segment { text, placeholders: 0, plain: true };
    match rng.below(10) {
        0..=2 => plain(
            (*rng.pick(&["SELECT", "a$b", "x::text", "1.5e3", "(", ", ", "naïve"])).to_owned(),
        ),
        3 => plain(doubled(rng, "'", "'")),
        4 => plain(doubled(rng, "\"", "\"")),
        5 => Segment { text: "?".to_owned(), placeholders: 1, plain: true },
        6 => plain(match dialect {
            Dialect::Postgres => dollar_quoted(rng),
            Dialect::Mysql => doubled(rng, "`", "`"),
            Dialect::Mssql => doubled(rng, "[", "]"),
        }),
        7 => plain(format!("-- don't {}\n", noise(rng, &["\n", "\r"]))),
        _ => {
            let (text, placeholders) = odd_segment(rng, dialect);
            Segment { text, placeholders, plain: false }
        }
    }
}

pub fn op_id(rng: &mut Rng) -> OpId {
    let len = *rng.pick(&[1, 8, 26, 64]);
    OpId::try_from(rng.text("abcXYZ019_-", len)).unwrap()
}

/// A query with its tag in front, as every SDK helper puts it, or later, or with no tag.
pub fn query(rng: &mut Rng, dialect: Dialect) -> Query {
    let mut segments: Vec<Segment> =
        (0..rng.between(1, 7)).map(|_| segment(rng, dialect)).collect();
    let at = match rng.below(10) {
        0..=5 => Some(0),
        6..=8 => Some(rng.below(segments.len() + 1)),
        _ => None,
    };
    if rng.chance(10) {
        // Text that ends inside a literal.
        segments.push(Segment { text: format!("'{DECOY}"), placeholders: 0, plain: false });
    }
    let (mut sql, mut stripped) = (String::new(), String::new());
    let mut tag = None;
    let must_strip = at.is_some_and(|at| segments[..at].iter().all(|segment| segment.plain));
    let placeholders = segments.iter().map(|segment| segment.placeholders).sum();
    for (i, segment) in segments.into_iter().enumerate() {
        if at == Some(i) {
            let op = op_id(rng);
            sql.extend(["/*reproit:", op.as_str(), "*/ "]);
            tag = Some(op);
        }
        for text in [&mut sql, &mut stripped] {
            *text += &segment.text;
            *text += "\t";
        }
    }
    Query { sql, stripped, must_strip: must_strip && tag.is_some(), tag, placeholders }
}

/// The scan may miss a tag after text that servers read in different ways. It must never return
/// anything but the whole SQL or the SQL without exactly the tag.
fn assert_stripped(query: &Query, got: &(Option<OpId>, String)) {
    let missed = *got == (None, query.sql.clone());
    let exact = (&got.0, &got.1) == (&query.tag, &query.stripped);
    assert!(exact || missed && !query.must_strip, "{:?}\ngave {got:?}", query.sql);
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// An `sp_executesql` call with `sql` as `nvarchar(max)`.
fn executesql(sql: &str) -> Vec<u8> {
    let data = utf16(sql);
    let mut out =
        vec![4, 0, 0, 0, 0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xE7, 0xFF, 0xFF, 9, 4, 0xD0, 0, 52];
    out.extend((data.len() as u64).to_le_bytes());
    out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
    [out, data, vec![0; 4]].concat()
}

/// The SQL in a request that the proxy sends on.
fn mssql_sql(kind: u8, payload: &[u8]) -> (Option<OpId>, String) {
    let request = parse_request(kind, payload).unwrap();
    let Call::Mssql { sql, .. } = request.call else { panic!("not a SQL Server call") };
    // The server gets the bytes of the call and not only its text.
    if let Some(rewritten) = request.rewritten {
        let sent =
            if kind == RPC { executesql(&sql) } else { [&[4, 0, 0, 0], &utf16(&sql)[..]].concat() };
        assert_eq!(rewritten, sent);
    }
    (request.tag, sql)
}

fn pg_sql(sql: &str) -> (Option<OpId>, String) {
    let mut trip = reproit_proxy::Trip::default();
    let frame = pg_frame(&encode_msg(b'Q', format!("{sql}\0").as_bytes())).unwrap().unwrap().0;
    let mut msg = parse_frontend(&frame).unwrap();
    let changed = trip.feed(&mut msg).unwrap();
    let TripCall { tag, .. } = trip.finish();
    let sent = msg.encode_sql_msg().unwrap();
    let FrontendMsg::Query { sql: out } = msg else { panic!("not a Query") };
    assert_eq!(sent, encode_msg(b'Q', format!("{out}\0").as_bytes()));
    assert_eq!(changed, out != sql);
    // Transaction statements take the op of an earlier one, and this connection has none.
    (tag, out)
}

pub fn check(rng: &mut Rng) {
    let pg = query(rng, Dialect::Postgres);
    assert_stripped(&pg, &strip_sql_tag(&pg.sql));
    if !pg.sql.contains('\0') {
        assert_stripped(&pg, &pg_sql(&pg.sql));
    }
    let mysql = query(rng, Dialect::Mysql);
    let (tag, sql, payload) = strip_tag(&[b"\x03", mysql.sql.as_bytes()].concat());
    assert_eq!(payload, tag.as_ref().map(|_| [b"\x03", sql.as_bytes()].concat()));
    assert_stripped(&mysql, &(tag, sql));
    assert_eq!(placeholder_count(&mysql.sql), mysql.placeholders, "{:?}", mysql.sql);
    let tds = query(rng, Dialect::Mssql);
    assert_stripped(&tds, &strip_mssql_tag(&tds.sql));
    let batch = [&[4, 0, 0, 0], &utf16(&tds.sql)[..]].concat();
    assert_stripped(&tds, &mssql_sql(SQL_BATCH, &batch));
    assert_stripped(&tds, &mssql_sql(RPC, &executesql(&tds.sql)));
    for query in [&pg, &mysql, &tds] {
        let _ = is_session_sql(&query.sql, rng.chance(50));
    }
}
