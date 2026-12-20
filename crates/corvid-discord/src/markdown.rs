//! Discord-flavoured markdown → AST. Pure, no I/O; the UI renders the AST.
//!
//! Supported (as Discord's client does): **bold**, *italic* / _italic_,
//! __underline__, ~~strike~~, ||spoiler||, `code`, ```lang fenced```,
//! `>` quote / `>>>` rest-of-message quote, # / ## / ### headings, -# subtext,
//! `-` / `*` / `1.` lists (one level of nesting), [masked](links), autolinked
//! URLs (<url> suppresses embeds but still links), mentions <@id> <@!id>
//! <@&role> <#channel>, @everyone / @here, custom emoji <:name:id> and
//! <a:name:id>, timestamps <t:unix> / <t:unix:R> (styles tTdDfFR), slash
//! command mentions </name:id>, escapes with backslash.
//!
//! The inline rules follow Discord's simple-markdown regexes (em / strong /
//! underline share one precedence level and the longest match wins, ties
//! going em > strong > underline, which is what makes `***x***` bold
//! italic and `___x___` underlined italic). Newlines inside a paragraph are
//! `Inline::LineBreak`s, blank lines included, so a paragraph keeps the
//! message's vertical layout exactly; block elements (quotes, headings,
//! lists, code blocks) consume the newline that separates them from text.
// SPDX-License-Identifier: MIT

use crate::model::Id;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    /// 1..=3.
    Heading(u8, Vec<Inline>),
    Subtext(Vec<Inline>),
    Quote(Vec<Block>),
    CodeBlock { lang: Option<String>, code: String },
    List { ordered: bool, start: u32, items: Vec<Vec<Block>> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inline {
    Text(String),
    Bold(Vec<Inline>),
    Italic(Vec<Inline>),
    Underline(Vec<Inline>),
    Strike(Vec<Inline>),
    Spoiler(Vec<Inline>),
    Code(String),
    /// Hard line break inside a paragraph.
    LineBreak,
    Link { url: String, label: Option<Vec<Inline>>, suppress_embed: bool },
    UserMention(Id),
    RoleMention(Id),
    ChannelMention(Id),
    Everyone,
    Here,
    CustomEmoji { id: Id, name: String, animated: bool },
    /// A unicode emoji sequence (rendered with the emoji font / twemoji).
    Emoji(String),
    /// style: one of t T d D f F R (default f).
    Timestamp { unix: i64, style: char },
    SlashCommand { name: String, id: Id },
}

/// Parse a message body. Never fails: malformed markup stays literal text.
pub fn parse(src: &str) -> Vec<Block> {
    parse_blocks(src, true)
}

/// True if the message is only 1..=30 emoji (custom or unicode) and
/// whitespace: Discord renders those "jumbo".
pub fn is_jumbo(blocks: &[Block]) -> bool {
    let [Block::Paragraph(inl)] = blocks else { return false };
    let mut n = 0;
    for i in inl {
        match i {
            Inline::Emoji(_) | Inline::CustomEmoji { .. } => n += 1,
            Inline::LineBreak => {}
            Inline::Text(t) if t.trim().is_empty() => {}
            _ => return false,
        }
    }
    (1..=30).contains(&n)
}

/// Plain text of inlines (for previews, notifications, search).
pub fn plain_text(inl: &[Inline]) -> String {
    let mut out = String::new();
    fn walk(inl: &[Inline], out: &mut String) {
        for i in inl {
            match i {
                Inline::Text(t) | Inline::Code(t) | Inline::Emoji(t) => out.push_str(t),
                Inline::Bold(c) | Inline::Italic(c) | Inline::Underline(c) | Inline::Strike(c) | Inline::Spoiler(c) => {
                    walk(c, out)
                }
                Inline::LineBreak => out.push('\n'),
                Inline::Link { url, label, .. } => match label {
                    Some(l) => walk(l, out),
                    None => out.push_str(url),
                },
                Inline::CustomEmoji { name, .. } => {
                    out.push(':');
                    out.push_str(name);
                    out.push(':');
                }
                Inline::Everyone => out.push_str("@everyone"),
                Inline::Here => out.push_str("@here"),
                Inline::UserMention(_) | Inline::RoleMention(_) | Inline::ChannelMention(_) => out.push('@'),
                Inline::Timestamp { unix, .. } => out.push_str(&unix.to_string()),
                Inline::SlashCommand { name, .. } => {
                    out.push('/');
                    out.push_str(name);
                }
            }
        }
    }
    walk(inl, &mut out);
    out
}

// ---- blocks -------------------------------------------------------------

fn parse_blocks(src: &str, allow_quote: bool) -> Vec<Block> {
    let mut out = Vec::new();
    let mut para = String::new();
    let mut i = 0;
    let mut line_start = true;
    let b = src.as_bytes();

    let flush = |para: &mut String, out: &mut Vec<Block>| {
        if para.ends_with('\n') {
            para.pop();
        }
        if !para.is_empty() {
            out.push(Block::Paragraph(parse_inline(para, false)));
        }
        para.clear();
    };

    while i < src.len() {
        let rest = &src[i..];
        if line_start {
            if allow_quote && let Some((len, content)) = match_quote(rest) {
                flush(&mut para, &mut out);
                out.push(Block::Quote(parse_blocks(&content, false)));
                i += len;
                continue;
            }
            if let Some((len, level, content)) = match_heading(rest) {
                flush(&mut para, &mut out);
                out.push(Block::Heading(level, parse_inline(content, false)));
                i += len;
                continue;
            }
            if let Some((len, content)) = match_subtext(rest) {
                flush(&mut para, &mut out);
                out.push(Block::Subtext(parse_inline(content, false)));
                i += len;
                continue;
            }
            if let Some((len, list)) = match_list(rest) {
                flush(&mut para, &mut out);
                out.push(list);
                i += len;
                continue;
            }
        }
        if rest.starts_with("```")
            && let Some((len, lang, code)) = match_fence(rest)
        {
            flush(&mut para, &mut out);
            out.push(Block::CodeBlock { lang, code });
            i += len;
            if b.get(i) == Some(&b'\n') {
                i += 1;
            }
            line_start = true;
            continue;
        }
        let c = rest.chars().next().unwrap_or('\0');
        if c == '\\' {
            // Keep escapes together so `\```` never opens a fence.
            para.push('\\');
            i += 1;
            if let Some(n) = src[i..].chars().next()
                && n != '\n'
            {
                para.push(n);
                i += n.len_utf8();
            }
            line_start = false;
            continue;
        }
        if c == '`' {
            // An inline code span may contain ``` ; skip over it whole.
            if let Some((len, _)) = match_inline_code(rest)
                && !rest.starts_with("```")
            {
                para.push_str(&rest[..len]);
                i += len;
                line_start = false;
                continue;
            }
        }
        para.push(c);
        i += c.len_utf8();
        line_start = c == '\n';
    }
    flush(&mut para, &mut out);
    out
}

/// Returns (bytes consumed incl. the trailing newline, line without it).
fn line(s: &str) -> (usize, &str) {
    match s.find('\n') {
        Some(n) => (n + 1, &s[..n]),
        None => (s.len(), s),
    }
}

/// `>>> rest` or consecutive `> line`s. Leading spaces allowed.
fn match_quote(s: &str) -> Option<(usize, String)> {
    let t = s.trim_start_matches(' ');
    let lead = s.len() - t.len();
    if let Some(rest) = t.strip_prefix(">>> ") {
        return Some((s.len(), rest.to_owned()));
    }
    let mut consumed = 0;
    let mut lines = Vec::new();
    loop {
        let cur = &s[consumed..];
        let tt = cur.trim_start_matches(' ');
        if tt.starts_with(">>>") || !tt.starts_with("> ") {
            break;
        }
        let (len, l) = line(cur);
        let l = l.trim_start_matches(' ');
        lines.push(&l[2..]);
        consumed += len;
        if cur.len() == len && !cur.ends_with('\n') {
            break;
        }
    }
    let _ = lead;
    if lines.is_empty() {
        return None;
    }
    Some((consumed, lines.join("\n")))
}

fn match_heading(s: &str) -> Option<(usize, u8, &str)> {
    let hashes = s.bytes().take_while(|c| *c == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let (len, l) = line(s);
    let after = &l[hashes..];
    if !after.starts_with(' ') {
        return None;
    }
    let content = after.trim();
    if content.is_empty() {
        return None;
    }
    Some((len, hashes as u8, content))
}

fn match_subtext(s: &str) -> Option<(usize, &str)> {
    let rest = s.strip_prefix("-# ")?;
    let (len, l) = line(rest);
    let content = l.trim();
    if content.is_empty() {
        return None;
    }
    Some((len + 3, content))
}

struct ListLine<'a> {
    indent: usize,
    ordered: bool,
    number: u32,
    content: &'a str,
}

fn list_line(l: &str) -> Option<ListLine<'_>> {
    let t = l.trim_start_matches(' ');
    let indent = l.len() - t.len();
    let (ordered, number, rest) = if let Some(r) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        (false, 0, r)
    } else {
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits > 9 || !t[digits..].starts_with(". ") {
            return None;
        }
        (true, t[..digits].parse().ok()?, &t[digits + 2..])
    };
    let content = rest.trim_start_matches(' ');
    if content.trim().is_empty() {
        return None;
    }
    Some(ListLine { indent, ordered, number, content })
}

fn match_list(s: &str) -> Option<(usize, Block)> {
    let (_, first_l) = line(s);
    let first = list_line(first_l)?;
    let base = first.indent;
    let mut consumed = 0;
    let mut items: Vec<Vec<Block>> = Vec::new();
    // nested lines of the current item
    let mut nested: Vec<ListLine<'_>> = Vec::new();
    let finish_nested = |items: &mut Vec<Vec<Block>>, nested: &mut Vec<ListLine<'_>>| {
        if nested.is_empty() {
            return;
        }
        let ordered = nested[0].ordered;
        let start = if ordered { nested[0].number } else { 1 };
        let sub: Vec<Vec<Block>> =
            nested.drain(..).map(|n| vec![Block::Paragraph(parse_inline(n.content, false))]).collect();
        if let Some(last) = items.last_mut() {
            last.push(Block::List { ordered, start, items: sub });
        }
    };
    while consumed < s.len() {
        let (len, l) = line(&s[consumed..]);
        let Some(ll) = list_line(l) else { break };
        if ll.indent >= base + 2 && !items.is_empty() {
            nested.push(ll);
        } else if ll.indent < base + 2 && ll.ordered == first.ordered {
            finish_nested(&mut items, &mut nested);
            items.push(vec![Block::Paragraph(parse_inline(ll.content, false))]);
        } else {
            break;
        }
        consumed += len;
    }
    finish_nested(&mut items, &mut nested);
    if items.is_empty() {
        return None;
    }
    Some((consumed, Block::List { ordered: first.ordered, start: if first.ordered { first.number } else { 1 }, items }))
}

/// Discord: /^```(?:([a-z0-9_+\-.#]+?)\n)?\n*([^\n][^]*?)\n*```/i
fn match_fence(s: &str) -> Option<(usize, Option<String>, String)> {
    let body = s.strip_prefix("```")?;
    let mut lang = None;
    let mut start = 0;
    let lang_len = body
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-' | b'.' | b'#'))
        .count();
    if lang_len > 0 && body.as_bytes().get(lang_len) == Some(&b'\n') {
        lang = Some(body[..lang_len].to_owned());
        start = lang_len + 1;
    }
    // try with the language first, then without (regex alternation backtracks)
    let attempt = |start: usize| -> Option<(usize, String)> {
        let mut p = start;
        while body.as_bytes().get(p) == Some(&b'\n') {
            p += 1;
        }
        let content_start = p;
        // content needs one non-newline char, then lazily up to ```
        let first = body[p..].chars().next()?;
        if first == '\n' {
            return None;
        }
        let mut q = p + first.len_utf8();
        loop {
            let close = body[q..].find("```")? + q;
            let mut end = close;
            while end > content_start + 1 && body.as_bytes()[end - 1] == b'\n' {
                end -= 1;
            }
            if end > content_start {
                return Some((3 + close + 3, body[content_start..end].to_owned()));
            }
            q = close + 1;
        }
    };
    if lang.is_some()
        && let Some((len, code)) = attempt(start)
    {
        return Some((len, lang, code));
    }
    attempt(0).map(|(len, code)| (len, None, code))
}

// ---- inline -------------------------------------------------------------

fn is_js_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Escape-aware lazy match of `open (?:\\[\s\S]|[^\\])+? close (?!close_char)`.
fn match_delimited_escaped<'a>(s: &'a str, open: &str, close: &str, not_after: char) -> Option<(usize, &'a str)> {
    let body = s.strip_prefix(open)?;
    let mut i = 0;
    let mut ntok = 0;
    while i < body.len() {
        let rest = &body[i..];
        if ntok > 0 && rest.starts_with(close) && !rest[close.len()..].starts_with(not_after) {
            return Some((open.len() + i + close.len(), &body[..i]));
        }
        let c = rest.chars().next()?;
        if c == '\\' {
            let n = rest[1..].chars().next()?;
            i += 1 + n.len_utf8();
        } else {
            i += c.len_utf8();
        }
        ntok += 1;
    }
    None
}

fn match_strong(s: &str) -> Option<(usize, &str)> {
    match_delimited_escaped(s, "**", "**", '*')
}

fn match_underline(s: &str) -> Option<(usize, &str)> {
    match_delimited_escaped(s, "__", "__", '_')
}

/// `^\*(?=\S)((?:\*\*|\\[\s\S]|\s+(?:\\[\s\S]|[^\s\*\\]|\*\*)|[^\s\*\\])+?)\*(?!\*)`
fn match_em_star(s: &str) -> Option<(usize, &str)> {
    let body = s.strip_prefix('*')?;
    if body.chars().next()?.is_whitespace() {
        return None;
    }
    let b = body.as_bytes();
    let mut i = 0;
    let mut ntok = 0;
    loop {
        if ntok > 0 && b.get(i) == Some(&b'*') && b.get(i + 1) != Some(&b'*') {
            return Some((i + 2, &body[..i]));
        }
        let rest = &body[i..];
        let c = rest.chars().next()?;
        if rest.starts_with("**") {
            i += 2;
        } else if c == '\\' {
            i += 1 + rest[1..].chars().next()?.len_utf8();
        } else if c.is_whitespace() {
            let ws: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
            i += ws;
            let r2 = &body[i..];
            let n = r2.chars().next()?;
            if r2.starts_with("**") {
                i += 2;
            } else if n == '\\' {
                i += 1 + r2[1..].chars().next()?.len_utf8();
            } else if n != '*' {
                i += n.len_utf8();
            } else {
                return None;
            }
        } else if c == '*' {
            return None;
        } else {
            i += c.len_utf8();
        }
        ntok += 1;
    }
}

/// `^\b_((?:__|\\[\s\S]|[^\\_])+?)_\b`
fn match_em_underscore(s: &str) -> Option<(usize, &str)> {
    let body = s.strip_prefix('_')?;
    let b = body.as_bytes();
    let mut i = 0;
    let mut ntok = 0;
    loop {
        if ntok > 0 && b.get(i) == Some(&b'_') {
            let next = body[i + 1..].chars().next();
            if !next.is_some_and(is_js_word) {
                return Some((i + 2, &body[..i]));
            }
        }
        let rest = &body[i..];
        let c = rest.chars().next()?;
        if rest.starts_with("__") {
            i += 2;
        } else if c == '\\' {
            i += 1 + rest[1..].chars().next()?.len_utf8();
        } else if c == '_' {
            return None;
        } else {
            i += c.len_utf8();
        }
        ntok += 1;
    }
}

/// `^~~([\s\S]+?)~~(?!_)`
fn match_strike(s: &str) -> Option<(usize, &str)> {
    let body = s.strip_prefix("~~")?;
    let mut i = body.chars().next()?.len_utf8();
    loop {
        let p = body[i..].find("~~")? + i;
        if !body[p + 2..].starts_with('_') {
            return Some((p + 4, &body[..p]));
        }
        i = p + 1;
    }
}

/// `^\|\|([\s\S]+?)\|\|`
fn match_spoiler(s: &str) -> Option<(usize, &str)> {
    let body = s.strip_prefix("||")?;
    let first = body.chars().next()?.len_utf8();
    let p = body[first..].find("||")? + first;
    Some((p + 4, &body[..p]))
}

/// `^(`+)([\s\S]*?[^`])\1(?!`)` with simple-markdown's space trimming.
fn match_inline_code(s: &str) -> Option<(usize, String)> {
    let run = s.bytes().take_while(|c| *c == b'`').count();
    for n in (1..=run).rev() {
        let body = &s[n..];
        let fence = &s[..n];
        let mut from = 0;
        while let Some(p) = body[from..].find(fence).map(|p| p + from) {
            // content = body[..p], must end with a non-backtick, closer not followed by `
            let ok_end = p > 0 && body.as_bytes()[p - 1] != b'`';
            let after = body.as_bytes().get(p + n);
            if ok_end && after != Some(&b'`') {
                let mut content = &body[..p];
                if content.starts_with(' ') && content.trim_start_matches(' ').starts_with('`') {
                    content = &content[1..];
                }
                if content.ends_with(' ') && content.trim_end_matches(' ').ends_with('`') {
                    content = &content[..content.len() - 1];
                }
                return Some((n + p + n, content.to_owned()));
            }
            from = p + 1;
        }
    }
    None
}

fn digits(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_digit).count()
}

/// `<...>` constructs: mentions, emoji, timestamps, slash commands, autolinks.
fn match_angle(s: &str) -> Option<(usize, Inline)> {
    let close = s.find('>')?;
    let inner = &s[1..close];
    let len = close + 1;
    let id = |t: &str| -> Option<Id> {
        (!t.is_empty() && digits(t) == t.len() && t.len() <= 20).then(|| t.parse().ok().map(Id)).flatten()
    };
    if let Some(r) = inner.strip_prefix("@&") {
        return Some((len, Inline::RoleMention(id(r)?)));
    }
    if let Some(r) = inner.strip_prefix('@') {
        let r = r.strip_prefix('!').unwrap_or(r);
        return Some((len, Inline::UserMention(id(r)?)));
    }
    if let Some(r) = inner.strip_prefix('#') {
        return Some((len, Inline::ChannelMention(id(r)?)));
    }
    if let Some(r) = inner.strip_prefix("t:") {
        let (num, style) = match r.split_once(':') {
            Some((n, st)) => {
                let mut ch = st.chars();
                let c = ch.next()?;
                if ch.next().is_some() || !"tTdDfFR".contains(c) {
                    return None;
                }
                (n, c)
            }
            None => (r, 'f'),
        };
        let neg = num.starts_with('-');
        let dg = &num[usize::from(neg)..];
        if dg.is_empty() || dg.len() > 17 || digits(dg) != dg.len() {
            return None;
        }
        return Some((len, Inline::Timestamp { unix: num.parse().ok()?, style }));
    }
    let emoji = |r: &str, animated: bool| -> Option<Inline> {
        let (name, idp) = r.split_once(':')?;
        if name.is_empty() || !name.chars().all(is_js_word) {
            return None;
        }
        Some(Inline::CustomEmoji { id: id(idp)?, name: name.to_owned(), animated })
    };
    if let Some(r) = inner.strip_prefix("a:") {
        return Some((len, emoji(r, true)?));
    }
    if let Some(r) = inner.strip_prefix(':') {
        return Some((len, emoji(r, false)?));
    }
    if let Some(r) = inner.strip_prefix('/') {
        let (name, idp) = r.rsplit_once(':')?;
        let parts: Vec<&str> = name.split(' ').collect();
        if parts.is_empty()
            || parts.len() > 3
            || parts.iter().any(|p| {
                p.is_empty() || p.chars().count() > 32 || !p.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
            })
        {
            return None;
        }
        return Some((len, Inline::SlashCommand { name: name.to_owned(), id: id(idp)? }));
    }
    // autolink: ^<([^: >]+:\/[^ >]+)>
    if (inner.starts_with("http://") || inner.starts_with("https://")) && !inner.contains(' ') && inner.len() > 8 {
        return Some((len, Inline::Link { url: inner.to_owned(), label: None, suppress_embed: true }));
    }
    None
}

/// `https?://[^\s<]+[^<.,:;"')\]\s]` with balanced-parenthesis handling.
fn match_url(s: &str) -> Option<(usize, String)> {
    let scheme = if s.starts_with("https://") {
        8
    } else if s.starts_with("http://") {
        7
    } else {
        return None;
    };
    let mut end = scheme;
    for c in s[scheme..].chars() {
        if c.is_whitespace() || c == '<' {
            break;
        }
        end += c.len_utf8();
    }
    loop {
        if end <= scheme {
            return None;
        }
        let last = s[..end].chars().next_back()?;
        let trim = match last {
            '.' | ',' | ':' | ';' | '"' | '\'' | ']' => true,
            ')' => {
                let u = &s[scheme..end];
                u.matches('(').count() < u.matches(')').count()
            }
            _ => false,
        };
        if !trim {
            break;
        }
        end -= last.len_utf8();
    }
    Some((end, s[..end].to_owned()))
}

/// `[label](url)` / `[label](<url>)` / `[label](url "title")`.
fn match_masked_link(s: &str) -> Option<(usize, &str, String, bool)> {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 1;
    let label_end = loop {
        match *b.get(i)? {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' if depth == 0 => break i,
            b']' => depth -= 1,
            b'\n' => return None,
            _ => {}
        }
        i += 1;
    };
    let label = &s[1..label_end];
    if label.trim().is_empty() || b.get(label_end + 1) != Some(&b'(') {
        return None;
    }
    let mut p = label_end + 2;
    while b.get(p) == Some(&b' ') {
        p += 1;
    }
    let (url, mut p, suppress) = if b.get(p) == Some(&b'<') {
        let close = s[p..].find('>')? + p;
        (s[p + 1..close].to_owned(), close + 1, true)
    } else {
        let start = p;
        let mut d = 0i32;
        while let Some(&c) = b.get(p) {
            match c {
                b'(' => d += 1,
                b')' if d == 0 => break,
                b')' => d -= 1,
                b' ' | b'\n' => break,
                _ => {}
            }
            p += 1;
        }
        (s[start..p].to_owned(), p, false)
    };
    while b.get(p) == Some(&b' ') {
        p += 1;
    }
    if matches!(b.get(p), Some(b'"') | Some(b'\'')) {
        let q = b[p];
        let close = s[p + 1..].find(q as char)? + p + 1;
        p = close + 1;
        while b.get(p) == Some(&b' ') {
            p += 1;
        }
    }
    if b.get(p) != Some(&b')') {
        return None;
    }
    let valid = (url.starts_with("https://") && url.len() > 8) || (url.starts_with("http://") && url.len() > 7);
    if !valid || url.contains(char::is_whitespace) {
        return None;
    }
    Some((p + 1, label, url, suppress))
}

struct Out {
    nodes: Vec<Inline>,
    text: String,
}

impl Out {
    fn flush(&mut self) {
        if !self.text.is_empty() {
            let t = std::mem::take(&mut self.text);
            split_emoji(&t, &mut self.nodes);
        }
    }
    fn push(&mut self, n: Inline) {
        self.flush();
        self.nodes.push(n);
    }
}

fn parse_inline(s: &str, in_link: bool) -> Vec<Inline> {
    let mut o = Out { nodes: Vec::new(), text: String::new() };
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        let c = rest.chars().next().unwrap_or('\0');
        match c {
            '\\' => {
                if let Some(n) = rest[1..].chars().next()
                    && !n.is_alphanumeric()
                    && !n.is_whitespace()
                {
                    o.text.push(n);
                    i += 1 + n.len_utf8();
                    continue;
                }
            }
            '\n' => {
                o.push(Inline::LineBreak);
                i += 1;
                continue;
            }
            '<' => {
                if let Some((len, node)) = match_angle(rest)
                    && !(in_link && matches!(node, Inline::Link { .. }))
                {
                    o.push(node);
                    i += len;
                    continue;
                }
            }
            'h' if !in_link => {
                if let Some((len, url)) = match_url(rest) {
                    o.push(Inline::Link { url, label: None, suppress_embed: false });
                    i += len;
                    continue;
                }
            }
            '[' if !in_link => {
                if let Some((len, label, url, suppress)) = match_masked_link(rest) {
                    o.push(Inline::Link { url, label: Some(parse_inline(label, true)), suppress_embed: suppress });
                    i += len;
                    continue;
                }
            }
            '@' => {
                if rest.starts_with("@everyone") {
                    o.push(Inline::Everyone);
                    i += 9;
                    continue;
                }
                if rest.starts_with("@here") {
                    o.push(Inline::Here);
                    i += 5;
                    continue;
                }
            }
            '*' => {
                // em (quality len+0.2) vs strong (len+0.1): longest wins, ties em.
                let em = match_em_star(rest);
                let strong = match_strong(rest);
                match (em, strong) {
                    (Some((el, ec)), Some((sl, _))) if el >= sl => {
                        o.push(Inline::Italic(parse_inline(ec, in_link)));
                        i += el;
                        continue;
                    }
                    (_, Some((sl, sc))) => {
                        o.push(Inline::Bold(parse_inline(sc, in_link)));
                        i += sl;
                        continue;
                    }
                    (Some((el, ec)), None) => {
                        o.push(Inline::Italic(parse_inline(ec, in_link)));
                        i += el;
                        continue;
                    }
                    _ => {}
                }
            }
            '_' => {
                let em = match_em_underscore(rest);
                let u = match_underline(rest);
                match (em, u) {
                    (Some((el, ec)), Some((ul, _))) if el >= ul => {
                        o.push(Inline::Italic(parse_inline(ec, in_link)));
                        i += el;
                        continue;
                    }
                    (_, Some((ul, uc))) => {
                        o.push(Inline::Underline(parse_inline(uc, in_link)));
                        i += ul;
                        continue;
                    }
                    (Some((el, ec)), None) => {
                        o.push(Inline::Italic(parse_inline(ec, in_link)));
                        i += el;
                        continue;
                    }
                    _ => {}
                }
            }
            '~' => {
                if let Some((len, inner)) = match_strike(rest) {
                    o.push(Inline::Strike(parse_inline(inner, in_link)));
                    i += len;
                    continue;
                }
            }
            '|' => {
                if let Some((len, inner)) = match_spoiler(rest) {
                    o.push(Inline::Spoiler(parse_inline(inner, in_link)));
                    i += len;
                    continue;
                }
            }
            '`' => {
                if let Some((len, code)) = match_inline_code(rest) {
                    o.push(Inline::Code(code));
                    i += len;
                    continue;
                }
                // An unmatched run of backticks is literal as a whole.
                let run = rest.bytes().take_while(|c| *c == b'`').count();
                o.text.push_str(&rest[..run]);
                i += run;
                continue;
            }
            _ => {}
        }
        o.text.push(c);
        i += c.len_utf8();
    }
    o.flush();
    o.nodes
}

// ---- emoji --------------------------------------------------------------

/// Is this grapheme cluster an emoji Discord renders as one?
pub fn is_emoji(g: &str) -> bool {
    if g.is_ascii() {
        return false;
    }
    let mut chars = g.chars();
    let first = chars.next().unwrap_or('\0');
    let single = chars.clone().next().is_none();
    // Text-presentation symbols (©, ®, ™, ↔, …) only count with VS16.
    if single && (first as u32) < 0x2300 {
        return false;
    }
    if emojis::get(g).is_some() {
        return true;
    }
    let stripped: String = g.chars().filter(|c| *c != '\u{fe0f}').collect();
    if stripped != g && emojis::get(&stripped).is_some() {
        return true;
    }
    if single {
        let mut with = g.to_owned();
        with.push('\u{fe0f}');
        return emojis::get(&with).is_some();
    }
    false
}

fn split_emoji(t: &str, out: &mut Vec<Inline>) {
    let push_text = |s: &str, out: &mut Vec<Inline>| {
        if s.is_empty() {
            return;
        }
        if let Some(Inline::Text(prev)) = out.last_mut() {
            prev.push_str(s);
        } else {
            out.push(Inline::Text(s.to_owned()));
        }
    };
    if t.is_ascii() {
        push_text(t, out);
        return;
    }
    let mut start = 0;
    for (idx, g) in t.grapheme_indices(true) {
        if is_emoji(g) {
            push_text(&t[start..idx], out);
            out.push(Inline::Emoji(g.to_owned()));
            start = idx + g.len();
        }
    }
    push_text(&t[start..], out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use Inline::*;

    fn t(s: &str) -> Inline {
        Text(s.into())
    }
    fn p(src: &str) -> Vec<Inline> {
        match parse(src).as_slice() {
            [Block::Paragraph(i)] => i.clone(),
            other => panic!("not one paragraph: {other:?}"),
        }
    }

    #[test]
    fn plain() {
        assert_eq!(p("hello world"), vec![t("hello world")]);
        assert_eq!(parse(""), vec![]);
    }

    #[test]
    fn bold_italic_underline() {
        assert_eq!(p("**b**"), vec![Bold(vec![t("b")])]);
        assert_eq!(p("*i*"), vec![Italic(vec![t("i")])]);
        assert_eq!(p("_i_"), vec![Italic(vec![t("i")])]);
        assert_eq!(p("__u__"), vec![Underline(vec![t("u")])]);
        assert_eq!(p("***bi***"), vec![Italic(vec![Bold(vec![t("bi")])])]);
        assert_eq!(p("___ui___"), vec![Italic(vec![Underline(vec![t("ui")])])]);
        assert_eq!(
            p("__***all***__"),
            vec![Underline(vec![Italic(vec![Bold(vec![t("all")])])])]
        );
        assert_eq!(p("*a **b** c*"), vec![Italic(vec![t("a "), Bold(vec![t("b")]), t(" c")])]);
    }

    #[test]
    fn star_inside_words_and_underscore_words() {
        assert_eq!(p("a*b*c"), vec![t("a"), Italic(vec![t("b")]), t("c")]);
        assert_eq!(p("snake_case_name"), vec![t("snake_case_name")]);
        assert_eq!(p("_a_b_"), vec![t("_a"), Italic(vec![t("b")])]);
        assert_eq!(p("a * not italic*"), vec![t("a * not italic*")]);
        assert_eq!(p("*not italic *"), vec![t("*not italic *")]);
        assert_eq!(p("2 * 3 * 4"), vec![t("2 * 3 * 4")]);
    }

    #[test]
    fn strike_spoiler() {
        assert_eq!(p("~~s~~"), vec![Strike(vec![t("s")])]);
        assert_eq!(p("||sp **b**||"), vec![Spoiler(vec![t("sp "), Bold(vec![t("b")])])]);
        assert_eq!(p("||||"), vec![t("||||")]);
        assert_eq!(p("~~a"), vec![t("~~a")]);
    }

    #[test]
    fn inline_code() {
        assert_eq!(p("`x`"), vec![Code("x".into())]);
        assert_eq!(p("``code with ` inside``"), vec![Code("code with ` inside".into())]);
        assert_eq!(p("`` `ticks` ``"), vec![Code("`ticks`".into())]);
        assert_eq!(p("`**not bold**`"), vec![Code("**not bold**".into())]);
        assert_eq!(p("a ` b"), vec![t("a ` b")]);
    }

    #[test]
    fn escapes() {
        assert_eq!(p(r"\*not\*"), vec![t("*not*")]);
        assert_eq!(p(r"\_\_x\_\_"), vec![t("__x__")]);
        assert_eq!(p(r"a\b"), vec![t(r"a\b")]);
        assert_eq!(p(r"\<@123>"), vec![t("<@123>")]);
    }

    #[test]
    fn fences() {
        assert_eq!(
            parse("```rust\nfn main() {}\n```"),
            vec![Block::CodeBlock { lang: Some("rust".into()), code: "fn main() {}".into() }]
        );
        assert_eq!(parse("```plain```"), vec![Block::CodeBlock { lang: None, code: "plain".into() }]);
        assert_eq!(
            parse("```\n\nmulti\nline\n\n```"),
            vec![Block::CodeBlock { lang: None, code: "multi\nline".into() }]
        );
        assert_eq!(
            parse("before ```x``` after"),
            vec![
                Block::Paragraph(vec![t("before ")]),
                Block::CodeBlock { lang: None, code: "x".into() },
                Block::Paragraph(vec![t(" after")])
            ]
        );
        assert_eq!(
            parse("text\n```\ncode **x**\n```\nmore"),
            vec![
                Block::Paragraph(vec![t("text")]),
                Block::CodeBlock { lang: None, code: "code **x**".into() },
                Block::Paragraph(vec![t("more")])
            ]
        );
        // language line only counts when followed by a newline
        assert_eq!(parse("```js```"), vec![Block::CodeBlock { lang: None, code: "js".into() }]);
        assert_eq!(p("``````"), vec![t("``````")]);
        assert_eq!(p("```unclosed"), vec![t("```unclosed")]);
    }

    #[test]
    fn headings_and_subtext() {
        assert_eq!(parse("# Big"), vec![Block::Heading(1, vec![t("Big")])]);
        assert_eq!(parse("### Small *it*"), vec![Block::Heading(3, vec![t("Small "), Italic(vec![t("it")])])]);
        assert_eq!(p("#nospace"), vec![t("#nospace")]);
        assert_eq!(p("#### four"), vec![t("#### four")]);
        assert_eq!(p("a # not heading"), vec![t("a # not heading")]);
        assert_eq!(
            parse("intro\n## Mid\nafter"),
            vec![Block::Paragraph(vec![t("intro")]), Block::Heading(2, vec![t("Mid")]), Block::Paragraph(vec![t("after")])]
        );
        assert_eq!(parse("-# small print"), vec![Block::Subtext(vec![t("small print")])]);
    }

    #[test]
    fn quotes() {
        assert_eq!(
            parse("> one\n> two\nout"),
            vec![
                Block::Quote(vec![Block::Paragraph(vec![t("one"), LineBreak, t("two")])]),
                Block::Paragraph(vec![t("out")])
            ]
        );
        assert_eq!(
            parse(">>> all\nof\nthis"),
            vec![Block::Quote(vec![Block::Paragraph(vec![t("all"), LineBreak, t("of"), LineBreak, t("this")])])]
        );
        assert_eq!(p(">not a quote"), vec![t(">not a quote")]);
        // no nesting: inner > is literal
        assert_eq!(parse("> > x"), vec![Block::Quote(vec![Block::Paragraph(vec![t("> x")])])]);
        assert_eq!(
            parse("> # head\n> - item"),
            vec![Block::Quote(vec![
                Block::Heading(1, vec![t("head")]),
                Block::List { ordered: false, start: 1, items: vec![vec![Block::Paragraph(vec![t("item")])]] }
            ])]
        );
        assert_eq!(
            parse("> ```\n> code\n> ```"),
            vec![Block::Quote(vec![Block::CodeBlock { lang: None, code: "code".into() }])]
        );
    }

    #[test]
    fn lists() {
        assert_eq!(
            parse("- a\n- b\n  - nested\n- c"),
            vec![Block::List {
                ordered: false,
                start: 1,
                items: vec![
                    vec![Block::Paragraph(vec![t("a")])],
                    vec![
                        Block::Paragraph(vec![t("b")]),
                        Block::List { ordered: false, start: 1, items: vec![vec![Block::Paragraph(vec![t("nested")])]] }
                    ],
                    vec![Block::Paragraph(vec![t("c")])],
                ]
            }]
        );
        assert_eq!(
            parse("3. three\n4. four"),
            vec![Block::List {
                ordered: true,
                start: 3,
                items: vec![vec![Block::Paragraph(vec![t("three")])], vec![Block::Paragraph(vec![t("four")])]]
            }]
        );
        assert_eq!(p("-not a list"), vec![t("-not a list")]);
        assert_eq!(p("1.5 apples"), vec![t("1.5 apples")]);
        assert_eq!(
            parse("* star item"),
            vec![Block::List { ordered: false, start: 1, items: vec![vec![Block::Paragraph(vec![t("star item")])]] }]
        );
    }

    #[test]
    fn paragraphs_keep_blank_lines() {
        assert_eq!(p("a\n\nb"), vec![t("a"), LineBreak, LineBreak, t("b")]);
    }

    #[test]
    fn urls() {
        let link = |u: &str| Link { url: u.into(), label: None, suppress_embed: false };
        assert_eq!(p("see https://example.com."), vec![t("see "), link("https://example.com"), t(".")]);
        assert_eq!(p("https://a.b/c?d=e,"), vec![link("https://a.b/c?d=e"), t(",")]);
        assert_eq!(
            p("(https://en.wikipedia.org/wiki/Rust_(programming_language))"),
            vec![t("("), link("https://en.wikipedia.org/wiki/Rust_(programming_language)"), t(")")]
        );
        assert_eq!(p("https://x.y/a_b_c"), vec![link("https://x.y/a_b_c")]);
        assert_eq!(
            p("<https://no.embed>"),
            vec![Link { url: "https://no.embed".into(), label: None, suppress_embed: true }]
        );
        assert_eq!(p("https://"), vec![t("https://")]);
    }

    #[test]
    fn masked_links() {
        assert_eq!(
            p("[**docs**](https://d.rs/x)"),
            vec![Link { url: "https://d.rs/x".into(), label: Some(vec![Bold(vec![t("docs")])]), suppress_embed: false }]
        );
        assert_eq!(
            p("[x](<https://d.rs>)"),
            vec![Link { url: "https://d.rs".into(), label: Some(vec![t("x")]), suppress_embed: true }]
        );
        assert_eq!(
            p("[t](https://a.b \"title\")"),
            vec![Link { url: "https://a.b".into(), label: Some(vec![t("t")]), suppress_embed: false }]
        );
        assert_eq!(p("[x](javascript:alert(1))"), vec![t("[x](javascript:alert(1))")]);
        assert_eq!(p("[](https://a.b)").len(), 3);
    }

    #[test]
    fn mentions_and_friends() {
        assert_eq!(
            p("<@1> <@!2> <@&3> <#4>"),
            vec![UserMention(Id(1)), t(" "), UserMention(Id(2)), t(" "), RoleMention(Id(3)), t(" "), ChannelMention(Id(4))]
        );
        assert_eq!(p("@everyone @here"), vec![Everyone, t(" "), Here]);
        assert_eq!(
            p("<:pog:55><a:dance:66>"),
            vec![
                CustomEmoji { id: Id(55), name: "pog".into(), animated: false },
                CustomEmoji { id: Id(66), name: "dance".into(), animated: true }
            ]
        );
        assert_eq!(
            p("<t:1700000000> <t:-5:R>"),
            vec![Timestamp { unix: 1_700_000_000, style: 'f' }, t(" "), Timestamp { unix: -5, style: 'R' }]
        );
        assert_eq!(p("<t:1:X>"), vec![t("<t:1:X>")]);
        assert_eq!(
            p("</ban user:77>"),
            vec![SlashCommand { name: "ban user".into(), id: Id(77) }]
        );
        assert_eq!(p("<@abc>"), vec![t("<@abc>")]);
        assert_eq!(p("a < b > c"), vec![t("a < b > c")]);
    }

    #[test]
    fn emoji_and_jumbo() {
        assert_eq!(p("hi 👋"), vec![t("hi "), Emoji("👋".into())]);
        assert!(is_jumbo(&parse("👍🏽 <:pog:1> 👨‍👩‍👧")));
        assert!(!is_jumbo(&parse("👍 text")));
        assert!(!is_jumbo(&parse("")));
        assert!(!is_jumbo(&parse(&"😀".repeat(31))));
        assert!(is_jumbo(&parse(&"😀".repeat(30))));
        assert!(!is_jumbo(&parse("© ™")));
        assert!(is_jumbo(&parse("❤️")));
        assert_eq!(p("ünïcödé"), vec![t("ünïcödé")]);
        assert!(!is_jumbo(&parse("`👍`")));
        assert!(is_jumbo(&parse("🇩🇪")));
    }

    #[test]
    fn never_panics_on_junk() {
        for s in ["*", "**", "***", "_", "__", "`", "``", "```", "||", "~~", "[", "[a](", "<", "<@", "<t:", "\\", "> ", ">>> ", "# ", "- ", "1. ", "-# ", "*\u{0301}*", "**\\", "_\\", "[\\", "*a\\"] {
            let _ = parse(s);
        }
    }
}
