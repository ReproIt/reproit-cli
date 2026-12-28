//! Fits a reply to the protocol of the replay connection. A capture holds the bytes that the
//! recording connection got, and the app can use the other protocol in replay, for example after
//! a client upgrade. RESP3 to RESP2 follows what Redis does for each type. RESP2 has fewer types,
//! so RESP2 to RESP3 goes by the command. A reply in the right protocol stays as it is.
//! Replies inside `EXEC` or a script change by type only, because no command names their shape.

use crate::resp::{blob_len, header};

/// A deeper reply is not converted. Redis commands nest a few levels.
const MAX_DEPTH: usize = 64;

enum Node<'a> {
    /// A one-line type: its type byte and its text.
    Line(u8, &'a [u8]),
    /// A length-prefixed type. `None` is the RESP2 null.
    Blob(u8, Option<&'a [u8]>),
    /// An aggregate. A map holds its keys and values in turn. `None` is the RESP2 null array.
    Many(u8, Option<Vec<Node<'a>>>),
}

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
    let (node, end) = parse(reply, 0, 0)?;
    // Some replies have more than one part, such as one confirmation for each channel.
    if end < reply.len() {
        return Some(reply.to_vec());
    }
    let node = match node {
        Node::Line(b'_', _) if !resp3 && has_null_array(args) => Node::Many(b'*', None),
        node => retype(node, resp3),
    };
    let node = if resp3 { to_resp3(node, shape(args)) } else { to_resp2(node, shape(args)) };
    let mut out = Vec::with_capacity(reply.len());
    write(&node, &mut out);
    Some(out)
}

fn parse(buf: &[u8], pos: usize, depth: usize) -> Option<(Node<'_>, usize)> {
    if depth > MAX_DEPTH {
        return None;
    }
    let ((kind, line), mut pos) = header(buf, pos).ok()??;
    let node = match kind {
        b'+' | b'-' | b':' | b'_' | b',' | b'#' | b'(' => Node::Line(kind, line),
        b'$' | b'!' | b'=' => match blob_len(line).ok()? {
            Some(len) => {
                let text = buf.get(pos..pos + len)?;
                pos += len + 2;
                Node::Blob(kind, Some(text))
            }
            None => Node::Blob(kind, None),
        },
        b'*' | b'~' | b'>' | b'%' | b'|' => {
            let Some(count) = blob_len(line).ok()? else {
                return Some((Node::Many(kind, None), pos));
            };
            let children = if matches!(kind, b'%' | b'|') { count * 2 } else { count };
            let mut items = Vec::with_capacity(children.min(1024));
            for _ in 0..children {
                let (item, next) = parse(buf, pos, depth + 1)?;
                items.push(item);
                pos = next;
            }
            // An attribute describes the element after it. No client needs it.
            if kind == b'|' {
                return parse(buf, pos, depth + 1);
            }
            Node::Many(kind, Some(items))
        }
        _ => return None,
    };
    Some((node, pos))
}

/// Changes each type that the protocol does not have.
fn retype(node: Node<'_>, resp3: bool) -> Node<'_> {
    match node {
        Node::Many(kind, items) => {
            let items = items.map(|all| all.into_iter().map(|n| retype(n, resp3)).collect());
            match items {
                None if resp3 => Node::Line(b'_', b""),
                items => Node::Many(if resp3 { kind } else { b'*' }, items),
            }
        }
        Node::Blob(_, None) if resp3 => Node::Line(b'_', b""),
        node if resp3 => node,
        Node::Line(b'_', _) => Node::Blob(b'$', None),
        Node::Line(b'#', text) => Node::Line(b':', if text == b"t" { b"1" } else { b"0" }),
        Node::Line(b',' | b'(', text) => Node::Blob(b'$', Some(text)),
        // The first four bytes name the format, such as `txt:`.
        Node::Blob(b'=', text) => Node::Blob(b'$', text.map(|t| t.get(4..).unwrap_or_default())),
        Node::Blob(b'!', text) => {
            let line = text.unwrap_or_default().split(|b| matches!(b, b'\r' | b'\n')).next();
            Node::Line(b'-', line.unwrap_or_default())
        }
        node => node,
    }
}

fn is_many(node: &Node) -> bool {
    matches!(node, Node::Many(..))
}

fn is_pair(node: &Node) -> bool {
    matches!(node, Node::Many(_, Some(items)) if items.len() == 2)
}

fn double(node: Node<'_>) -> Node<'_> {
    match node {
        Node::Blob(b'$', Some(text)) => Node::Line(b',', text),
        node => node,
    }
}

fn pairs(items: Vec<Node<'_>>) -> Vec<Node<'_>> {
    let mut items = items.into_iter();
    std::iter::from_fn(|| Some(Node::Many(b'*', Some(vec![items.next()?, items.next()?]))))
        .collect()
}

fn flatten(items: Vec<Node<'_>>) -> Vec<Node<'_>> {
    let inner = |node| match node {
        Node::Many(_, Some(items)) => items,
        node => vec![node],
    };
    items.into_iter().flat_map(inner).collect()
}

/// The RESP2 form of a reply whose types are already RESP2. A map is a flat list by then.
fn to_resp2(node: Node<'_>, shape: Shape) -> Node<'_> {
    let Node::Many(kind, Some(items)) = node else { return node };
    let items = match shape {
        // Only a RESP3 reply to these commands was a map, and its keys are not arrays.
        Shape::Streams if items.len() % 2 == 0 && !items.first().is_some_and(is_many) => {
            pairs(items)
        }
        Shape::Pairs(_) if items.iter().all(is_pair) => flatten(items),
        _ => items,
    };
    Node::Many(kind, Some(items))
}

fn to_resp3(node: Node<'_>, shape: Shape) -> Node<'_> {
    let (kind, items) = match node {
        Node::Many(kind, Some(items)) => (kind, items),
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
    Node::Many(kind, Some(items))
}

fn write(node: &Node, out: &mut Vec<u8>) {
    let mut line = |kind: u8, text: &[u8]| {
        out.push(kind);
        out.extend_from_slice(text);
        out.extend_from_slice(b"\r\n");
    };
    match node {
        Node::Line(kind, text) => line(*kind, text),
        Node::Blob(kind, Some(text)) => {
            line(*kind, text.len().to_string().as_bytes());
            out.extend_from_slice(text);
            out.extend_from_slice(b"\r\n");
        }
        Node::Blob(kind, None) | Node::Many(kind, None) => line(*kind, b"-1"),
        Node::Many(kind, Some(items)) => {
            let count = if *kind == b'%' { items.len() / 2 } else { items.len() };
            line(*kind, count.to_string().as_bytes());
            for item in items {
                write(item, out);
            }
        }
    }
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
