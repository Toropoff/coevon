//! Check script arguments with the same tree used to reject examples.
//! A regex only locates possible calls. The argument list and literal are
//! read from syntax nodes, including comments and line breaks between tokens.
use super::{route_key, Side};
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use tree_sitter::{Node, Tree};

static CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:(?P<provider>@(?:\w+\.)?(?:route|get|post|put|patch|delete|websocket|api_route)|",
        r"\b(?:app|router|server)\.(?:get|post|put|patch|delete|use|all))|",
        r"(?P<method>\.(?:emit|on|once|addListener|publish|subscribe)|",
        r"\b(?:ipcMain\.(?:handle|on|once)|ipcRenderer\.(?:invoke|send|sendSync)|",
        r"webContents\.send|localStorage\.(?:getItem|setItem)|",
        r"fetch|urlopen|(?:axios|requests|httpx)\.\w+)))\b(?:\s*(?P<open>\())?",
    ))
    .unwrap()
});

pub(super) fn handles_provider(call: &str) -> bool {
    call.starts_with('@')
        || ["app.", "router.", "server."]
            .iter()
            .any(|p| call.starts_with(p))
}

pub(super) fn possible(text: &str) -> bool {
    CALL.is_match(text)
}

pub(super) fn handles_message(call: &str) -> bool {
    call.starts_with('.')
        || ["ipcMain.", "ipcRenderer.", "webContents.", "localStorage."]
            .iter()
            .any(|p| call.starts_with(p))
}

pub(super) fn handles_request(call: &str) -> bool {
    ["fetch", "urlopen", "requests.", "httpx.", "axios."]
        .iter()
        .any(|p| call.starts_with(p))
}

#[derive(Default)]
pub(super) struct Calls {
    pub providers: BTreeMap<usize, BTreeSet<String>>,
    pub requests: BTreeMap<usize, BTreeSet<String>>,
    pub messages: BTreeMap<String, BTreeSet<(usize, Side)>>,
}

impl Calls {
    /// Keep the direct calls recognized by v5 separate until the caller
    /// compares their actual locations with this scan. The same connection
    /// can be written twice on one line using two different spellings.
    pub fn read(tree: &Tree, src: &str) -> (Option<Self>, Self) {
        let mut direct = None;
        let mut additional = Self::default();
        for m in CALL.captures_iter(src) {
            let provider = m.name("provider");
            let method = provider.or_else(|| m.name("method")).unwrap();
            let (args, result) = if let Some(open) = m.name("open") {
                let result = if provider.is_some() {
                    &mut additional
                } else {
                    direct.get_or_insert_with(Self::default)
                };
                let Some(args) = tree
                    .root_node()
                    .descendant_for_byte_range(open.start(), open.end())
                    .and_then(|n| n.parent())
                else {
                    continue;
                };
                (args, result)
            } else {
                // Type arguments, optional calls and comments can separate
                // the callee and '('. Let the parser pair them, never search
                // forward for the next argument list in the file.
                let Some(args) = arguments_after(tree, method.end()) else {
                    continue;
                };
                (args, &mut additional)
            };
            if !matches!(args.kind(), "arguments" | "argument_list") {
                continue;
            }
            let Some(call) = args
                .parent()
                .filter(|n| matches!(n.kind(), "call" | "call_expression"))
            else {
                continue;
            };
            let Some(function) = call.child_by_field_name("function") else {
                continue;
            };
            let line = if function.end_byte() == method.end()
                && function.start_byte()
                    <= method.start() + usize::from(method.as_str().starts_with('@'))
            {
                function.end_position().row + 1
            } else {
                // During error recovery a broken import can absorb the next
                // callee, leaving its argument list intact. Only accept a
                // complete name immediately before that list on a later line.
                let Some(recovered) = args.prev_named_sibling().filter(|n| {
                    n.is_error()
                        && n.start_byte() <= method.start()
                        && n.end_byte() == method.end()
                        && n.end_position().row > function.end_position().row
                }) else {
                    continue;
                };
                let end = recovered.end_position();
                if !super::in_code(
                    tree,
                    end.row,
                    end.column.saturating_sub(1),
                    super::ROUTE_RULES,
                ) {
                    continue;
                }
                end.row + 1
            };
            let mut cursor = args.walk();
            let mut values = args.named_children(&mut cursor).filter(|n| !n.is_extra());
            let name = method.as_str();
            if provider.is_some() {
                // Never publish a path prefix from a concatenation as a
                // complete endpoint. Decorators may also use path= or rule=.
                if let Some(key) = endpoint(values, src)
                    .and_then(|arg| literal(arg, src, true))
                    .and_then(|path| route_key(&path))
                {
                    result.providers.entry(line).or_default().insert(key);
                }
                continue;
            }
            if handles_request(name) {
                if let Some(key) = request(name, values, src)
                    .and_then(|arg| literal(arg, src, true))
                    .and_then(|path| route_key(&path))
                {
                    result.requests.entry(line).or_default().insert(key);
                }
                continue;
            }
            let Some(key) = values.next().and_then(|arg| literal(arg, src, false)) else {
                continue;
            };
            let side = match name {
                ".on" | ".once" | ".addListener" | "ipcMain.on" | "ipcMain.once"
                | "ipcMain.handle" => {
                    let decorator = call.kind() == "call"
                        && call.parent().is_some_and(|p| p.kind() == "decorator");
                    if !decorator && values.next().is_none() {
                        continue;
                    }
                    Side::Takes
                }
                ".subscribe" | "localStorage.getItem" => Side::Takes,
                _ => Side::Gives,
            };
            result.messages.entry(key).or_default().insert((line, side));
        }
        (direct, additional)
    }
}

fn arguments_after(tree: &Tree, end: usize) -> Option<Node<'_>> {
    let last = tree.root_node().descendant_for_byte_range(end - 1, end)?;
    if last.end_byte() != end || !matches!(last.kind(), "identifier" | "property_identifier") {
        return None;
    }
    let parent = last.parent()?;
    let callee = if matches!(parent.kind(), "member_expression" | "attribute") {
        parent
    } else {
        last
    };
    let call = callee.parent()?;
    if call.child_by_field_name("function")? != callee {
        return None;
    }
    call.child_by_field_name("arguments")
}

fn endpoint<'a>(args: impl Iterator<Item = Node<'a>>, src: &str) -> Option<Node<'a>> {
    for (index, arg) in args.enumerate() {
        if arg.kind() == "keyword_argument" {
            let name = &src[arg.child_by_field_name("name")?.byte_range()];
            if matches!(name, "path" | "rule") {
                return arg.child_by_field_name("value");
            }
        } else if index == 0 {
            return Some(arg);
        }
    }
    None
}

fn request<'a>(
    method: &str,
    mut args: impl Iterator<Item = Node<'a>>,
    src: &str,
) -> Option<Node<'a>> {
    if method == "fetch" {
        return args.next();
    }
    // The client libraries also expose URL builders and configuration
    // helpers. Only take the URL from a known request operation.
    let index = match method.split_once('.') {
        None if method == "urlopen" => 0,
        Some(("requests" | "httpx", "request") | ("httpx", "stream")) => 1,
        Some((
            "axios" | "requests" | "httpx",
            "get" | "post" | "put" | "patch" | "delete" | "head" | "options",
        ))
        | Some(("axios", "postForm" | "putForm" | "patchForm")) => 0,
        _ => return None,
    };
    for (position, arg) in args.enumerate() {
        if arg.kind() == "keyword_argument" {
            if &src[arg.child_by_field_name("name")?.byte_range()] == "url" {
                return arg.child_by_field_name("value");
            }
        } else if position == index {
            return Some(arg);
        }
    }
    None
}

fn literal(mut arg: Node<'_>, src: &str, route: bool) -> Option<String> {
    // These wrappers do not change a value. Never descend into a binary
    // expression: a literal prefix is not the requested route or event.
    while matches!(
        arg.kind(),
        "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
    ) {
        let mut c = arg.walk();
        arg = arg.named_children(&mut c).find(|n| !n.is_extra())?;
    }
    if !matches!(arg.kind(), "string" | "template_string") || arg.has_error() {
        return None;
    }
    let raw = &src[arg.byte_range()];
    let quoted = raw.strip_prefix(['f', 'F']).unwrap_or(raw);
    let quote = quoted.chars().next()?;
    if !matches!(quote, '\'' | '"' | '\x60') {
        return None;
    }
    let body = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
    if body.is_empty() || body.contains(['\\', '\n', '\r']) {
        return None;
    }
    let mut from = arg.end_byte() - 1 - body.len();
    let mut value = String::new();
    let mut cursor = arg.walk();
    for item in arg
        .named_children(&mut cursor)
        .filter(|n| matches!(n.kind(), "template_substitution" | "interpolation"))
    {
        if !route {
            return None;
        }
        value.push_str(src.get(from..item.start_byte())?);
        value.push_str("{}");
        from = item.end_byte();
    }
    value.push_str(src.get(from..arg.end_byte() - 1)?);
    Some(value)
}
