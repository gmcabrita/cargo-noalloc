//! Allocation-free scanning of single lines of textual LLVM IR.

/// The first place `needle` occurs in `hay`. `str::find` with a string
/// pattern builds a searcher on every call, which dominates on short IR
/// lines; this scans for the first byte instead.
pub fn find(hay: &str, needle: &str) -> Option<usize> {
    let bytes = hay.as_bytes();
    let first = *needle.as_bytes().first()?;
    let mut from = 0;
    while let Some(i) = bytes[from..].iter().position(|&b| b == first) {
        let at = from + i;
        if bytes[at..].starts_with(needle.as_bytes()) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Every place `needle` occurs in `hay`, without overlaps.
pub fn find_all<'a>(hay: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut from = 0;
    std::iter::from_fn(move || {
        let at = from + find(&hay[from..], needle)?;
        from = at + needle.len();
        Some(at)
    })
}

pub fn contains(hay: &str, needle: &str) -> bool {
    find(hay, needle).is_some()
}

/// The bytes of a bare LLVM identifier.
const NAME_BYTES: [bool; 256] = name_bytes();

const fn name_bytes() -> [bool; 256] {
    let mut table = [false; 256];
    let mut b: u8 = 0;
    loop {
        table[b as usize] = b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$' | b'-');
        if b == u8::MAX {
            return table;
        }
        b += 1;
    }
}

/// The index just past a quoted string starting at `start`.
pub fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && bytes[i] != b'"' {
        i += 1;
    }
    i + 1
}

/// Reads an LLVM identifier after its sigil, quoted or bare, and returns
/// it with the index just past it.
pub fn read_name(text: &str, start: usize) -> (&str, usize) {
    let bytes = text.as_bytes();
    if bytes.get(start) == Some(&b'"') {
        let end = skip_string(bytes, start).min(bytes.len());
        let inner = text.get(start + 1..end.saturating_sub(1)).unwrap_or("");
        return (inner, end);
    }
    let len = bytes[start.min(bytes.len())..]
        .iter()
        .take_while(|&&c| NAME_BYTES[usize::from(c)])
        .count();
    (&text[start..start + len], start + len)
}

/// The first global name on a line, such as a `define`'s function.
pub fn first_global_name(line: &str) -> Option<&str> {
    let at = line.find('@')?;
    Some(read_name(line, at + 1).0).filter(|n| !n.is_empty())
}

/// The part of a `define` or `declare` line after its parameter list.
pub fn after_params(line: &str) -> &str {
    let Some(at) = line.find('@') else { return "" };
    let (_, name_end) = read_name(line, at + 1);
    let bytes = line.as_bytes();
    let mut depth = 0u32;
    let mut i = name_end;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = skip_string(bytes, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return &line[i + 1..];
                }
            }
            _ => {}
        }
        i += 1;
    }
    ""
}

/// The decimal number at the start of `text`.
pub fn leading_number(text: &str) -> Option<u32> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    text[..digits].parse().ok()
}

/// The number of a metadata attachment such as `!dbg !12`.
pub fn metadata_ref(text: &str, key: &str) -> Option<u32> {
    leading_number(&text[find(text, key)? + key.len()..])
}

pub fn block_label(line: &str) -> Option<&str> {
    if let Some(quoted) = line.strip_prefix('"') {
        return Some(&quoted[..quoted.find('"')?]);
    }
    Some(&line[..line.find(':')?])
}

/// An instruction without its `%x = `.
pub fn strip_assignment(inst: &str) -> &str {
    if inst.starts_with('%')
        && let Some(eq) = find(inst, " = ")
    {
        return &inst[eq + 3..];
    }
    inst
}

/// An instruction's opcode. An instruction without operands, such as
/// `unreachable, !dbg !12`, has its metadata after a comma.
pub fn opcode(inst: &str) -> &str {
    let mut words = inst.split_ascii_whitespace();
    let first = words.next().unwrap_or("");
    let word = match first {
        "tail" | "musttail" | "notail" => words.next().unwrap_or(""),
        _ => first,
    };
    word.trim_end_matches(',')
}

/// The blocks an instruction can branch to.
pub fn labels(inst: &str) -> impl Iterator<Item = &str> + '_ {
    find_all(inst, "label %").map(move |i| read_name(inst, i + "label %".len()).0)
}

/// The callee of a `call` or `invoke`: the first `@name(` or `%name(`,
/// with its sigil and span. Types and attributes before it never contain
/// either. None for inline assembly.
pub fn find_callee(inst: &str) -> Option<(u8, &str, usize)> {
    if let Some(asm) = find(inst, " asm ") {
        let first_sigil = inst.find(['@', '%']).unwrap_or(usize::MAX);
        if asm < first_sigil {
            return None;
        }
    }
    let bytes = inst.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            i = skip_string(bytes, i);
            continue;
        }
        if c == b'@' || c == b'%' {
            let (name, end) = read_name(inst, i + 1);
            if bytes.get(end) == Some(&b'(') && !name.is_empty() {
                return Some((c, name, i));
            }
            i = end.max(i + 1);
            continue;
        }
        i += 1;
    }
    None
}

/// Calls `found` with each global symbol an instruction or initializer
/// mentions, apart from LLVM intrinsics and the one starting at `skip`
/// (the callee). A symbol can come more than once.
pub fn global_refs<'a>(text: &'a str, skip: Option<usize>, mut found: impl FnMut(&'a str)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = skip_string(bytes, i);
                continue;
            }
            // Metadata such as `!dbg !12` and `!{...}` carries no symbols
            // the code uses; stop at the first attachment.
            b'!' if bytes[i..].starts_with(b"!dbg")
                || (0 < i
                    && bytes[i - 1] == b' '
                    && bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic)) =>
            {
                return;
            }
            b'@' => {
                let (name, end) = read_name(text, i + 1);
                if skip != Some(i) && !name.is_empty() && !name.starts_with("llvm.") {
                    found(name);
                }
                i = end.max(i + 1);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_substrings() {
        assert_eq!(find("call @f(), !dbg !12", "!dbg !"), Some(11));
        assert_eq!(find("a!b!dbg", "!dbg"), Some(3));
        assert_eq!(find("abc", "x"), None);
    }

    #[test]
    fn reads_quoted_and_bare_names() {
        assert_eq!(read_name("@\"a b\"(", 1), ("a b", 6));
        assert_eq!(read_name("@_ZN1a$b.c-1(", 1), ("_ZN1a$b.c-1", 12));
        assert_eq!(read_name("@", 1), ("", 1));
    }

    #[test]
    fn finds_the_callee_but_not_inline_assembly() {
        let (sigil, name, _) = find_callee("call void @\"f.g\"(ptr @x)").unwrap();
        assert_eq!((sigil, name), (b'@', "f.g"));
        let (sigil, name, _) = find_callee("call i32 %fp(i64 1)").unwrap();
        assert_eq!((sigil, name), (b'%', "fp"));
        assert_eq!(
            find_callee("call void asm sideeffect \"\", \"r\"(ptr @x)"),
            None
        );
    }

    #[test]
    fn lists_global_references_outside_strings_and_metadata() {
        let inst =
            "call void @f(ptr @a, ptr @llvm.x, ptr \"@s\", ptr @a), !dbg !3, !alias.scope !{@b}";
        let mut refs = Vec::new();
        global_refs(inst, find(inst, "@f"), |r| refs.push(r));
        assert_eq!(refs, vec!["a", "a"]);
    }

    #[test]
    fn reads_an_opcode_followed_by_metadata() {
        assert_eq!(opcode("unreachable, !dbg !12"), "unreachable");
        assert_eq!(opcode("tail call void @f()"), "call");
    }

    #[test]
    fn reads_metadata_refs_and_parameter_lists() {
        let inst = "call void @p() #9, !dbg !20";
        assert_eq!(metadata_ref(inst, "!dbg !"), Some(20));
        assert_eq!(
            after_params("define void @f(ptr (i8)) #4 !dbg !1 {"),
            " #4 !dbg !1 {"
        );
    }

    proptest::proptest! {
        #[test]
        fn find_agrees_with_std(hay in "[a-c!# \n]{0,40}", needle in "[a-c!#]{1,4}") {
            proptest::prop_assert_eq!(find(&hay, &needle), hay.find(&needle));
            let ours: Vec<usize> = find_all(&hay, &needle).collect();
            let std: Vec<usize> = hay.match_indices(needle.as_str()).map(|(i, _)| i).collect();
            proptest::prop_assert_eq!(ours, std);
        }

        #[test]
        fn scanning_any_line_never_panics(line in "\\PC{0,80}") {
            let _callee = find_callee(&line);
            global_refs(&line, None, |_| {});
            let _tail = after_params(&line);
            let _labels: Vec<&str> = labels(&line).collect();
            let _parts = (opcode(&line), strip_assignment(&line), block_label(&line));
        }
    }
}
