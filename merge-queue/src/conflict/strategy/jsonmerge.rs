//! A JSON object merged member by member (package.json, package-lock.json, composer.json): the
//! text of every member is kept as it was written, so the file keeps its layout and only the
//! members both sides changed are looked into.
use super::units::{merge_units, three, Inner, Split, Unit};

/// How many objects are looked into: the file's own members, then the members of a section.
const LEVELS: usize = 1;

struct Obj {
    /// Everything up to and including the opening brace, and the gap before the first member.
    before: String,
    members: Vec<Unit>,
    /// From the end of the last member to the end of the text: the closing brace and what follows.
    after: String,
    pretty: bool,
    sep: String,
}

fn skip_string(b: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < b.len() && b[i] != b'"' {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    i + 1
}

/// The key of a member, as written between its quotes, and the text after its colon.
fn member_parts(text: &str) -> Option<(&str, &str, &str)> {
    let t = text.trim_start();
    let b = t.as_bytes();
    if b.first() != Some(&b'"') {
        return None;
    }
    let end = skip_string(b, 0);
    let colon = end + t[end..].find(':')?;
    let value_at = colon + 1 + (t[colon + 1..].len() - t[colon + 1..].trim_start().len());
    Some((&t[1..end - 1], &t[..value_at], &t[value_at..]))
}

fn parse(text: &str) -> Option<Obj> {
    let b = text.as_bytes();
    let open = text.find(|c: char| !c.is_whitespace()).filter(|i| b[*i] == b'{')?;
    let (mut i, mut depth, mut from) = (open + 1, 0usize, open + 1);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let close = loop {
        if i % 4096 == 0 {
            crate::conflict::guard::tick();
        }
        match *b.get(i)? {
            b'"' => {
                i = skip_string(b, i);
                continue;
            }
            b'{' | b'[' => depth += 1,
            b']' => depth = depth.checked_sub(1)?,
            b'}' if depth == 0 => {
                spans.push((from, i));
                break i;
            }
            b'}' => depth -= 1,
            b',' if depth == 0 => {
                spans.push((from, i));
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    };
    let body = &text[open + 1..close];
    let pretty = body.contains('\n');
    let mut members = Vec::new();
    let (mut first_gap, mut sep, mut last_end) = (String::new(), ",".to_string(), open + 1);
    for (n, (s, e)) in spans.iter().enumerate() {
        let raw = text[*s..*e].trim();
        if raw.is_empty() {
            if spans.len() == 1 {
                break;
            }
            return None;
        }
        let start = s + (text[*s..*e].len() - text[*s..*e].trim_start().len());
        let gap = &text[*s..start];
        let indent = if pretty { gap.rsplit('\n').next().unwrap_or("") } else { "" };
        if n == 0 {
            first_gap = if pretty { String::new() } else { gap.to_string() };
        } else if n == 1 && !pretty {
            sep = format!(",{gap}");
        }
        members.push(Unit { key: member_parts(raw)?.0.to_string(), text: format!("{indent}{raw}") });
        last_end = start + raw.len();
    }
    Some(Obj { before: format!("{}{first_gap}", &text[..=open]), members, after: text[last_end..].to_string(), pretty, sep })
}

fn render(o: &Obj, texts: &[String]) -> String {
    if texts.is_empty() {
        return format!("{}{}", o.before.trim_end(), o.after.trim_start_matches([' ', '\t', '\r', '\n']));
    }
    if o.pretty {
        format!("{}\n{}{}", o.before, texts.join(",\n"), o.after)
    } else {
        format!("{}{}{}", o.before, texts.join(&o.sep), o.after)
    }
}

/// The three versions of an object (a file's whole text, or a member's value), merged.
pub fn merge_json(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    object(base, ours, theirs, 0)
}

fn object(base: &str, ours: &str, theirs: &str, depth: usize) -> Result<String, String> {
    let read = |t: &str| parse(t).ok_or_else(|| "not a JSON object it can read".to_string());
    let (b, o, t) = (read(base)?, read(ours)?, read(theirs)?);
    let split = |x: &Obj| Split::new(String::new(), x.members.clone());
    let inner = |b: &Unit, o: &Unit, t: &Unit| member(b, o, t, depth);
    let inner: Inner = &inner;
    let (_, texts) = merge_units(&split(&b), &split(&o), &split(&t), inner)?;
    let pair = |x: &Obj| (x.before.clone(), x.after.clone());
    let (pb, po, pt) = (pair(&b), pair(&o), pair(&t));
    let shell = three(&pb, &po, &pt).ok_or("both sides changed how the object is written")?.clone();
    let own = if shell.0 == o.before { &o } else { &t };
    Ok(render(&Obj { before: shell.0, members: Vec::new(), after: shell.1, pretty: own.pretty, sep: own.sep.clone() }, &texts))
}

fn member(b: &Unit, o: &Unit, t: &Unit, depth: usize) -> Result<String, String> {
    let ((_, _, vb), (_, po, vo), (_, _, vt)) = (member_parts(&b.text).ok_or("no key")?, member_parts(&o.text).ok_or("no key")?, member_parts(&t.text).ok_or("no key")?);
    // A section (`dependencies`, `packages`) is looked into; what is in it is an entry, kept whole.
    if depth >= LEVELS || ![vb, vo, vt].iter().all(|v| v.starts_with('{')) {
        return Err("both sides changed it".into());
    }
    let indent = &o.text[..o.text.len() - o.text.trim_start().len()];
    Ok(format!("{indent}{po}{}", object(vb, vo, vt, depth + 1)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PKG: &str = "{\n  \"name\": \"app\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  },\n  \"dependencies\": {\n    \"a\": \"^1.0.0\",\n    \"c\": \"^1.0.0\"\n  },\n  \"engines\": {\"node\": \">=18\"}\n}\n";

    #[test]
    fn dependencies_added_by_both_sides_are_both_in_the_result_and_the_layout_is_kept() {
        let ours = PKG.replace("    \"c\": \"^1.0.0\"\n", "    \"b\": \"^2.0.0\",\n    \"c\": \"^1.0.0\"\n");
        let theirs = PKG.replace("    \"c\": \"^1.0.0\"\n", "    \"c\": \"^1.0.0\",\n    \"d\": \"^3.0.0\"\n");
        let m = merge_json(PKG, &ours, &theirs).unwrap();
        assert_eq!(m, PKG.replace("    \"c\": \"^1.0.0\"\n", "    \"b\": \"^2.0.0\",\n    \"c\": \"^1.0.0\",\n    \"d\": \"^3.0.0\"\n"));
        assert!(serde_json::from_str::<serde_json::Value>(&m).is_ok());
    }

    #[test]
    fn a_dependency_both_bumped_differently_is_left_and_one_bump_lands() {
        let bump = |v: &str| PKG.replace("\"a\": \"^1.0.0\"", &format!("\"a\": \"{v}\""));
        assert_eq!(merge_json(PKG, &bump("^1.1.0"), PKG).unwrap(), bump("^1.1.0"));
        let e = merge_json(PKG, &bump("^1.1.0"), &bump("^1.2.0")).unwrap_err();
        assert_eq!(e, "`dependencies`: `a`: both sides changed it");
    }

    #[test]
    fn a_compact_object_is_merged_too_and_stays_compact() {
        let ours = PKG.replace("{\"node\": \">=18\"}", "{\"node\": \">=18\", \"npm\": \">=9\"}");
        let theirs = PKG.replace("{\"node\": \">=18\"}", "{\"node\": \">=18\", \"pnpm\": \">=8\"}");
        let m = merge_json(PKG, &ours, &theirs).unwrap();
        assert!(m.contains("\"engines\": {\"node\": \">=18\", \"npm\": \">=9\", \"pnpm\": \">=8\"}"), "{m}");
    }

    #[test]
    fn a_member_one_side_deleted_and_the_other_left_alone_is_gone() {
        let ours = PKG.replace("  \"scripts\": {\n    \"build\": \"tsc\"\n  },\n", "");
        let m = merge_json(PKG, &ours, &PKG.replace("\"a\": \"^1.0.0\"", "\"a\": \"^1.5.0\"")).unwrap();
        assert!(!m.contains("scripts") && m.contains("^1.5.0"), "{m}");
        assert!(serde_json::from_str::<serde_json::Value>(&m).is_ok());
    }

    #[test]
    fn text_that_is_not_an_object_is_not_merged() {
        assert!(merge_json("[1]", "[1,2]", "[1,3]").is_err());
        assert!(merge_json("{\"a\": 1", "{\"a\": 2}", "{\"a\": 1}").is_err());
    }

    #[test]
    fn strings_with_braces_and_escapes_do_not_confuse_the_scan() {
        let base = "{\n  \"a\": \"}{,\\\"\",\n  \"b\": 1\n}\n";
        let ours = base.replace("\"b\": 1", "\"b\": 2");
        assert_eq!(merge_json(base, &ours, base).unwrap(), ours);
        let added = base.replace("\"b\": 1", "\"b\": 1,\n  \"c\": 3");
        assert_eq!(merge_json(base, &ours, &added).unwrap(), "{\n  \"a\": \"}{,\\\"\",\n  \"b\": 2,\n  \"c\": 3\n}\n");
        assert_eq!(merge_json(base, &ours, &base.replace("\"b\": 1", "\"b\": 3")).unwrap_err(), "`b`: both sides changed it");
    }
}
