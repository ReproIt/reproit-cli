//! Fits a reply to the protocol of the replay connection. A capture holds the bytes that the
//! recording connection got, and the app can use the other protocol in replay, for example after
//! a client upgrade. RESP3 to RESP2 follows what Redis does for each type. RESP2 has fewer types,
//! so RESP2 to RESP3 goes by the command. A reply in the right protocol stays as it is.
//! Replies inside `EXEC` or a script change by type only, because no command names their shape.

use reproit_capsule::wire::resp::{Data, Resp, read};

/// How the reply of a command differs between the protocols, apart from the types.
#[derive(Clone, Copy)]
enum Shape {
    Plain,
    /// A flat list in RESP2, a map in RESP3.
    Map,
    /// An array in RESP2, a set in RESP3.
    Set,
    /// `[key, entries]` arrays in RESP2, a map in RESP3.
    Streams,
    /// A score, or a list of scores: a string in RESP2, a double in RESP3.
    Score,
    /// A member or a rank, then a score.
    SecondScore,
    /// A flat list in RESP2, a list of pairs in RESP3. The flag is true for scores.
    Pairs(bool),
}

fn shape(args: &[Vec<u8>]) -> Shape {
    let word = |i: usize| args.get(i).map(|arg| arg.to_ascii_uppercase()).unwrap_or_default();
    let has =
        |wanted: &str| args.iter().skip(2).any(|arg| arg.eq_ignore_ascii_case(wanted.as_bytes()));
    match word(0).as_slice() {
        b"HGETALL" | b"HELLO" => Shape::Map,
        b"CONFIG" if word(1) == b"GET" => Shape::Map,
        b"SMEMBERS" | b"SINTER" | b"SUNION" | b"SDIFF" => Shape::Set,
        b"SPOP" if args.len() > 2 => Shape::Set,
        b"XREAD" | b"XREADGROUP" => Shape::Streams,
        b"ZSCORE" | b"ZINCRBY" | b"ZMSCORE" => Shape::Score,
        b"ZADD" if has("INCR") => Shape::Score,
        b"ZRANK" | b"ZREVRANK" if has("WITHSCORE") => Shape::SecondScore,
        b"ZPOPMIN" | b"ZPOPMAX" if args.len() == 2 => Shape::SecondScore,
        b"ZPOPMIN" | b"ZPOPMAX" => Shape::Pairs(true),
        b"HRANDFIELD" if has("WITHVALUES") => Shape::Pairs(false),
        command if command.starts_with(b"Z") && has("WITHSCORES") => Shape::Pairs(true),
        _ => Shape::Plain,
    }
}

/// True when RESP2 answers "no result" with a null array and not a null string.
fn has_null_array(args: &[Vec<u8>]) -> bool {
    const COMMANDS: &[&str] = &[
        "BLPOP",
        "BRPOP",
        "BZPOPMIN",
        "BZPOPMAX",
        "LMPOP",
        "BLMPOP",
        "ZMPOP",
        "BZMPOP",
        "XREAD",
        "XREADGROUP",
        "EXEC",
    ];
    let Some(name) = args.first() else { return false };
    let counted = args.len() > 2
        && (name.eq_ignore_ascii_case(b"LPOP") || name.eq_ignore_ascii_case(b"RPOP"));
    counted || COMMANDS.iter().any(|known| name.eq_ignore_ascii_case(known.as_bytes()))
}

/// The reply to `args` in RESP3 or RESP2. `None` when the reply is not complete RESP, or nests
/// deeper than the limit.
pub(crate) fn fit(args: &[Vec<u8>], reply: &[u8], resp3: bool) -> Option<Vec<u8>> {
    let mut parts = read(reply)?;
    drop_attributes(&mut parts);
    // Some replies have more than one part, such as one confirmation for each channel.
    let Ok([node]) = <[Resp; 1]>::try_from(parts) else { return Some(reply.to_vec()) };
    let node = match node {
        Resp { kind: b'_', .. } if !resp3 && has_null_array(args) => line(b'*', "-1"),
        node => retype(node, resp3),
    };
    let node = if resp3 { to_resp3(node, shape(args)) } else { to_resp2(node, shape(args)) };
    let mut out = Vec::with_capacity(reply.len());
    node.write(&mut out);
    Some(out)
}

fn line(kind: u8, text: &str) -> Resp {
    Resp { kind, data: Data::Line(text.to_owned()) }
}

fn many(kind: u8, items: Vec<Resp>) -> Resp {
    Resp { kind, data: Data::Items(items) }
}

/// An attribute describes the element after it. No client needs it.
fn drop_attributes(items: &mut Vec<Resp>) {
    items.retain(|item| item.kind != b'|');
    for item in items {
        if let Data::Items(items) = &mut item.data {
            drop_attributes(items);
        }
    }
}

/// Changes each type that the protocol does not have.
fn retype(Resp { kind, data }: Resp, resp3: bool) -> Resp {
    match (kind, data) {
        (_, Data::Items(items)) => {
            let items = items.into_iter().map(|item| retype(item, resp3)).collect();
            many(if resp3 { kind } else { b'*' }, items)
        }
        // The null string and the null array of RESP2.
        (b'$' | b'*', Data::Line(_)) if resp3 => line(b'_', ""),
        (_, data) if resp3 => Resp { kind, data },
        (b'_', _) => line(b'$', "-1"),
        (b'#', Data::Line(text)) => line(b':', if text == "t" { "1" } else { "0" }),
        (b',' | b'(', Data::Line(text)) => Resp { kind: b'$', data: Data::Blob(text.into()) },
        // The first four bytes name the format, such as `txt:`.
        (b'=', Data::Blob(text)) => {
            Resp { kind: b'$', data: Data::Blob(text.get(4..).unwrap_or_default().to_vec()) }
        }
        (b'!', Data::Blob(text)) => {
            let first = text.split(|b| matches!(b, b'\r' | b'\n')).next().unwrap_or_default();
            line(b'-', &String::from_utf8_lossy(first))
        }
        (_, data) => Resp { kind, data },
    }
}

fn is_many(node: &Resp) -> bool {
    matches!(node.data, Data::Items(_))
}

fn is_pair(node: &Resp) -> bool {
    matches!(&node.data, Data::Items(items) if items.len() == 2)
}

fn double(node: Resp) -> Resp {
    match node {
        Resp { kind: b'$', data: Data::Blob(text) } => line(b',', &String::from_utf8_lossy(&text)),
        node => node,
    }
}

fn pairs(items: Vec<Resp>) -> Vec<Resp> {
    let mut items = items.into_iter();
    std::iter::from_fn(|| Some(many(b'*', vec![items.next()?, items.next()?]))).collect()
}

fn flatten(items: Vec<Resp>) -> Vec<Resp> {
    let inner = |node: Resp| match node.data {
        Data::Items(items) => items,
        data => vec![Resp { kind: node.kind, data }],
    };
    items.into_iter().flat_map(inner).collect()
}

/// The RESP2 form of a reply whose types are already RESP2. A map is a flat list by then.
fn to_resp2(node: Resp, shape: Shape) -> Resp {
    let Resp { kind, data: Data::Items(items) } = node else { return node };
    let items = match shape {
        // Only a RESP3 reply to these commands was a map, and its keys are not arrays.
        Shape::Streams if items.len() % 2 == 0 && !items.first().is_some_and(is_many) => {
            pairs(items)
        }
        Shape::Pairs(_) if items.iter().all(is_pair) => flatten(items),
        _ => items,
    };
    many(kind, items)
}

fn to_resp3(node: Resp, shape: Shape) -> Resp {
    let (kind, items) = match node {
        Resp { kind, data: Data::Items(items) } => (kind, items),
        node if matches!(shape, Shape::Score) => return double(node),
        node => return node,
    };
    let flat = kind == b'*' && items.len() % 2 == 0;
    let (kind, items) = match shape {
        Shape::Map if flat => (b'%', items),
        Shape::Set if kind == b'*' => (b'~', items),
        Shape::Streams if kind == b'*' && items.iter().all(is_pair) => (b'%', flatten(items)),
        Shape::Score => (kind, items.into_iter().map(double).collect()),
        Shape::SecondScore if items.len() == 2 => {
            let score = |(i, node)| if i == 1 { double(node) } else { node };
            (kind, items.into_iter().enumerate().map(score).collect())
        }
        Shape::Pairs(scored) if flat && !items.iter().any(is_many) => {
            let score = |(i, node)| if scored && i % 2 == 1 { double(node) } else { node };
            (kind, pairs(items.into_iter().enumerate().map(score).collect()))
        }
        _ => (kind, items),
    };
    many(kind, items)
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn a_reply_of_several_parts_stays_whole() {
        let args = [b"SUBSCRIBE".to_vec(), b"a".to_vec(), b"b".to_vec()];
        let reply = b"*3\r\n+subscribe\r\n+a\r\n:1\r\n*3\r\n+subscribe\r\n+b\r\n:2\r\n";
        for resp3 in [false, true] {
            assert_eq!(fit(&args, reply, resp3).as_deref(), Some(&reply[..]));
        }
    }
}
