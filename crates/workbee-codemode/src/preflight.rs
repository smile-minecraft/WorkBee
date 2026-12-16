//! Zero-side-effect pre-flight validation for Code Mode JavaScript snippets.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §5.1 before any sandbox runtime or host callback
//! is created:
//! 1. Script non-empty and byte length `<= max_script_bytes` (default 16 KiB).
//! 2. Static lexical scan blocking dynamic escape constructs (`globalThis`, `Function`,
//!    `eval`, `Proxy`, `Reflect`, `constructor`/`__proto__`/`prototype`, `import`/`export`,
//!    `with`, dynamic `tools[...]` / `mcp[...]`, and aliasing/destructuring `tools` or `mcp`)
//!    and verifying every `tools.<method>` / `mcp.<server>.<tool>` call exists and is
//!    permitted under the active [`PolicyProfile`](workbee_core::PolicyProfile).
//! 3. QuickJS `Module::declare` (`JS_EVAL_FLAG_COMPILE_ONLY`) syntax compilation check with
//!    zero execution and zero host bindings.

use rquickjs::context::intrinsic;
use rquickjs::{Context, Exception, Module, Runtime};

use crate::error::{PreflightRejection, PreflightRejectionKind};
use crate::registry::{SymbolStatus, ToolRegistry};

/// Identifiers that are unconditionally forbidden as standalone references in Code Mode scripts.
const FORBIDDEN_GLOBALS: &[&str] = &[
    "eval",
    "Function",
    "AsyncFunction",
    "GeneratorFunction",
    "AsyncGeneratorFunction",
    "globalThis",
    "Proxy",
    "Reflect",
    "import",
    "export",
    "with",
];

/// Property names that are unconditionally forbidden (prototype / constructor escape chains).
const FORBIDDEN_PROPERTIES: &[&str] = &[
    "constructor",
    "__proto__",
    "prototype",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

/// Runs zero-side-effect pre-flight validation on `code`.
///
/// On failure, returns a [`PreflightRejection`] with `consumes_step == false`.
pub fn run_preflight(
    code: &str,
    registry: &ToolRegistry,
    max_script_bytes: usize,
) -> Result<(), PreflightRejection> {
    if code.trim().is_empty() {
        return Err(PreflightRejection::new(
            PreflightRejectionKind::EmptyScript,
            "script must not be empty",
            Some(1),
            None,
        ));
    }

    if code.len() > max_script_bytes {
        return Err(PreflightRejection::new(
            PreflightRejectionKind::ScriptTooLarge {
                actual_bytes: code.len(),
                max_bytes: max_script_bytes,
            },
            format!(
                "script length {} bytes exceeds hard limit of {} bytes",
                code.len(),
                max_script_bytes
            ),
            None,
            None,
        ));
    }

    // 1. Lexical scan: brace balance, forbidden dynamic escapes, and tools/mcp symbol checks.
    let tokens = tokenize_js(code)?;
    validate_tokens(&tokens, registry)?;

    // 2. QuickJS compile-only syntax check (zero execution, zero host bindings).
    compile_check_quickjs(code)?;

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    StringLit(String),
    Dot,
    QuestionDot,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Colon,
    Comma,
    Semicolon,
    Operator,
    Number,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
}

/// Lexes a JavaScript snippet into tokens while descending into template literal `${ ... }`
/// expressions so hidden escapes inside templates are never missed.
fn tokenize_js(code: &str) -> Result<Vec<Token>, PreflightRejection> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut tokens = Vec::new();
    // Tracks active template literal interpolation brace depths.
    let mut template_brace_stack: Vec<usize> = Vec::new();
    let mut brace_depth: isize = 0;

    while i < len {
        let b = bytes[i];

        // Whitespace
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }

        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PreflightRejection::new(
                    PreflightRejectionKind::SyntaxError,
                    "unterminated block comment",
                    Some(line),
                    None,
                ));
            }
            continue;
        }

        // Regex literal heuristic: `/` after expression-introducing tokens.
        if b == b'/' && can_start_regex(tokens.last()) {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\n' {
                    break;
                }
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == b'[' {
                    in_class = true;
                } else if c == b']' {
                    in_class = false;
                } else if c == b'/' && !in_class {
                    i += 1;
                    while i < len && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(PreflightRejection::new(
                    PreflightRejectionKind::SyntaxError,
                    "unterminated regular expression literal",
                    Some(line),
                    None,
                ));
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(String::new()),
                line,
            });
            continue;
        }

        // Single or double quoted string
        if b == b'\'' || b == b'"' {
            let quote = b;
            let start_line = line;
            i += 1;
            let mut lit = String::new();
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' && i + 1 < len {
                    let next = bytes[i + 1];
                    if next == b'\n' {
                        line += 1;
                    } else {
                        lit.push(next as char);
                    }
                    i += 2;
                    continue;
                }
                if c == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == b'\n' {
                    break;
                }
                lit.push(c as char);
                i += 1;
            }
            if !closed {
                return Err(PreflightRejection::new(
                    PreflightRejectionKind::SyntaxError,
                    "unterminated string literal",
                    Some(start_line),
                    None,
                ));
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(lit),
                line: start_line,
            });
            continue;
        }

        // Template literal `` `...` ``
        if b == b'`' {
            let start_line = line;
            i += 1;
            let res = scan_template_segment(bytes, &mut i, &mut line);
            match res {
                TemplateSegment::Closed(lit) => {
                    tokens.push(Token {
                        kind: TokenKind::StringLit(lit),
                        line: start_line,
                    });
                }
                TemplateSegment::Interpolation(lit) => {
                    tokens.push(Token {
                        kind: TokenKind::StringLit(lit),
                        line: start_line,
                    });
                    // Push current brace depth so matching `}` resumes the template literal.
                    template_brace_stack.push(brace_depth.max(0) as usize);
                    brace_depth += 1;
                    tokens.push(Token {
                        kind: TokenKind::LBrace,
                        line,
                    });
                }
                TemplateSegment::Unterminated => {
                    return Err(PreflightRejection::new(
                        PreflightRejectionKind::SyntaxError,
                        "unterminated template literal",
                        Some(start_line),
                        None,
                    ));
                }
            }
            continue;
        }

        // Identifiers (ASCII + `$` + `_`; also allow non-ASCII UTF-8 bytes inside identifiers)
        if is_ident_start(b) {
            let start = i;
            let start_line = line;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = code[start..i].to_string();
            tokens.push(Token {
                kind: TokenKind::Ident(ident),
                line: start_line,
            });
            continue;
        }

        // Numeric literal
        if b.is_ascii_digit() {
            let start_line = line;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Number,
                line: start_line,
            });
            continue;
        }

        // Punctuation
        match b {
            b'?' if i + 1 < len && bytes[i + 1] == b'.' => {
                tokens.push(Token {
                    kind: TokenKind::QuestionDot,
                    line,
                });
                i += 2;
            }
            b'.' => {
                tokens.push(Token {
                    kind: TokenKind::Dot,
                    line,
                });
                i += 1;
            }
            b'(' => {
                tokens.push(Token {
                    kind: TokenKind::LParen,
                    line,
                });
                i += 1;
            }
            b')' => {
                tokens.push(Token {
                    kind: TokenKind::RParen,
                    line,
                });
                i += 1;
            }
            b'[' => {
                tokens.push(Token {
                    kind: TokenKind::LBracket,
                    line,
                });
                i += 1;
            }
            b']' => {
                tokens.push(Token {
                    kind: TokenKind::RBracket,
                    line,
                });
                i += 1;
            }
            b'{' => {
                brace_depth += 1;
                tokens.push(Token {
                    kind: TokenKind::LBrace,
                    line,
                });
                i += 1;
            }
            b'}' => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return Err(PreflightRejection::new(
                        PreflightRejectionKind::SyntaxError,
                        "unexpected closing brace '}'",
                        Some(line),
                        None,
                    ));
                }
                tokens.push(Token {
                    kind: TokenKind::RBrace,
                    line,
                });
                i += 1;

                // Resume enclosing template literal if this `}` closed a `${ ... }` interpolation.
                if let Some(&saved_depth) = template_brace_stack.last()
                    && saved_depth == brace_depth as usize
                {
                    template_brace_stack.pop();
                    let seg_line = line;
                    match scan_template_segment(bytes, &mut i, &mut line) {
                        TemplateSegment::Closed(lit) => {
                            tokens.push(Token {
                                kind: TokenKind::StringLit(lit),
                                line: seg_line,
                            });
                        }
                        TemplateSegment::Interpolation(lit) => {
                            tokens.push(Token {
                                kind: TokenKind::StringLit(lit),
                                line: seg_line,
                            });
                            template_brace_stack.push(brace_depth as usize);
                            brace_depth += 1;
                            tokens.push(Token {
                                kind: TokenKind::LBrace,
                                line,
                            });
                        }
                        TemplateSegment::Unterminated => {
                            return Err(PreflightRejection::new(
                                PreflightRejectionKind::SyntaxError,
                                "unterminated template literal",
                                Some(seg_line),
                                None,
                            ));
                        }
                    }
                }
            }
            b':' => {
                tokens.push(Token {
                    kind: TokenKind::Colon,
                    line,
                });
                i += 1;
            }
            b',' => {
                tokens.push(Token {
                    kind: TokenKind::Comma,
                    line,
                });
                i += 1;
            }
            b';' => {
                tokens.push(Token {
                    kind: TokenKind::Semicolon,
                    line,
                });
                i += 1;
            }
            _ => {
                tokens.push(Token {
                    kind: TokenKind::Operator,
                    line,
                });
                i += 1;
            }
        }
    }

    Ok(tokens)
}

enum TemplateSegment {
    Closed(String),
    Interpolation(String),
    Unterminated,
}

fn scan_template_segment(bytes: &[u8], i: &mut usize, line: &mut usize) -> TemplateSegment {
    let len = bytes.len();
    let mut lit = String::new();
    while *i < len {
        let c = bytes[*i];
        if c == b'\\' && *i + 1 < len {
            let next = bytes[*i + 1];
            if next == b'\n' {
                *line += 1;
            } else {
                lit.push(next as char);
            }
            *i += 2;
            continue;
        }
        if c == b'`' {
            *i += 1;
            return TemplateSegment::Closed(lit);
        }
        if c == b'$' && *i + 1 < len && bytes[*i + 1] == b'{' {
            *i += 2;
            return TemplateSegment::Interpolation(lit);
        }
        if c == b'\n' {
            *line += 1;
        }
        lit.push(c as char);
        *i += 1;
    }
    TemplateSegment::Unterminated
}

fn can_start_regex(prev: Option<&Token>) -> bool {
    match prev.map(|t| &t.kind) {
        None => true,
        Some(
            TokenKind::LParen
            | TokenKind::LBracket
            | TokenKind::LBrace
            | TokenKind::Comma
            | TokenKind::Semicolon
            | TokenKind::Colon
            | TokenKind::Operator,
        ) => true,
        Some(TokenKind::Ident(word)) => matches!(
            word.as_str(),
            "return"
                | "throw"
                | "case"
                | "typeof"
                | "void"
                | "delete"
                | "in"
                | "instanceof"
                | "of"
                | "await"
        ),
        _ => false,
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_property_access_prev(tokens: &[Token], idx: usize) -> bool {
    idx > 0
        && matches!(
            tokens[idx - 1].kind,
            TokenKind::Dot | TokenKind::QuestionDot
        )
}

fn is_object_literal_key(tokens: &[Token], idx: usize) -> bool {
    let next_is_colon = tokens
        .get(idx + 1)
        .is_some_and(|t| t.kind == TokenKind::Colon);
    if !next_is_colon {
        return false;
    }
    if idx == 0 {
        return false;
    }
    matches!(tokens[idx - 1].kind, TokenKind::LBrace | TokenKind::Comma)
}

fn validate_tokens(tokens: &[Token], registry: &ToolRegistry) -> Result<(), PreflightRejection> {
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        match &tok.kind {
            TokenKind::StringLit(lit) => {
                // Block bracket access to constructor/prototype chains even via string literal.
                if FORBIDDEN_PROPERTIES.contains(&lit.as_str())
                    && i > 0
                    && tokens[i - 1].kind == TokenKind::LBracket
                {
                    return Err(PreflightRejection::new(
                        PreflightRejectionKind::ForbiddenConstruct,
                        format!("dynamic access to forbidden property '{lit}' is not allowed"),
                        Some(tok.line),
                        Some(lit.clone()),
                    ));
                }
            }
            TokenKind::Ident(ident) => {
                let is_prop = is_property_access_prev(tokens, i);
                let is_obj_key = is_object_literal_key(tokens, i);

                // Always block prototype / constructor chain properties.
                if FORBIDDEN_PROPERTIES.contains(&ident.as_str()) {
                    return Err(PreflightRejection::new(
                        PreflightRejectionKind::ForbiddenConstruct,
                        format!("access to '{ident}' is forbidden in Code Mode sandbox"),
                        Some(tok.line),
                        Some(ident.clone()),
                    ));
                }

                // Block forbidden globals / dynamic execution constructs.
                if !is_prop && !is_obj_key && FORBIDDEN_GLOBALS.contains(&ident.as_str()) {
                    return Err(PreflightRejection::new(
                        PreflightRejectionKind::ForbiddenConstruct,
                        format!("use of '{ident}' is forbidden in Code Mode sandbox"),
                        Some(tok.line),
                        Some(ident.clone()),
                    ));
                }

                // Enforce strict static call syntax for `tools.<method>(...)`.
                if !is_prop && !is_obj_key && ident == "tools" {
                    let Some(Token {
                        kind: TokenKind::Dot,
                        ..
                    }) = tokens.get(i + 1)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            "dynamic access or aliasing of 'tools' is forbidden; use direct 'tools.<method>(...)' calls",
                            Some(tok.line),
                            Some("tools".to_string()),
                        ));
                    };
                    let Some(Token {
                        kind: TokenKind::Ident(method),
                        line: method_line,
                    }) = tokens.get(i + 2)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            "invalid member access on 'tools'; expected static identifier",
                            Some(tok.line),
                            Some("tools".to_string()),
                        ));
                    };
                    // MCP tools are not built-ins under `tools.*`: they live in their own top-level
                    // namespace. Telling the model to invoke 'tools.mcp(...)' directly here would
                    // only loop — it must instead learn the `mcp.*` namespace and look its tools
                    // up with `search_tools`.
                    if method == "mcp" {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::UnknownTool,
                            "no tool is registered as 'tools.mcp': MCP tools are exposed in the \
                             top-level namespace as 'mcp.<server>.<tool>(...)', not under \
                             'tools.*'. Call `search_tools` to list them",
                            Some(tok.line),
                            Some("tools.mcp".to_string()),
                        ));
                    }
                    if !matches!(
                        tokens.get(i + 3),
                        Some(Token {
                            kind: TokenKind::LParen,
                            ..
                        })
                    ) {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            format!(
                                "aliasing or non-call reference to 'tools.{method}' is forbidden; invoke 'tools.{method}(...)' directly"
                            ),
                            Some(*method_line),
                            Some(format!("tools.{method}")),
                        ));
                    }

                    let qualified = format!("tools.{method}");
                    check_registry_symbol(registry, &qualified, *method_line)?;
                    i += 3;
                    continue;
                }

                // Enforce strict static call syntax for `mcp.<server>.<tool>(...)`.
                if !is_prop && !is_obj_key && ident == "mcp" {
                    let Some(Token {
                        kind: TokenKind::Dot,
                        ..
                    }) = tokens.get(i + 1)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            "dynamic access or aliasing of 'mcp' is forbidden; use direct 'mcp.<server>.<tool>(...)' calls",
                            Some(tok.line),
                            Some("mcp".to_string()),
                        ));
                    };
                    let Some(Token {
                        kind: TokenKind::Ident(server),
                        line: server_line,
                    }) = tokens.get(i + 2)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            "invalid server access on 'mcp'; expected static identifier",
                            Some(tok.line),
                            Some("mcp".to_string()),
                        ));
                    };
                    let Some(Token {
                        kind: TokenKind::Dot,
                        ..
                    }) = tokens.get(i + 3)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            format!(
                                "dynamic access or aliasing of 'mcp.{server}' is forbidden; use direct 'mcp.{server}.<tool>(...)' calls"
                            ),
                            Some(*server_line),
                            Some(format!("mcp.{server}")),
                        ));
                    };
                    let Some(Token {
                        kind: TokenKind::Ident(tool),
                        line: tool_line,
                    }) = tokens.get(i + 4)
                    else {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            format!(
                                "invalid tool access on 'mcp.{server}'; expected static identifier"
                            ),
                            Some(*server_line),
                            Some(format!("mcp.{server}")),
                        ));
                    };
                    if !matches!(
                        tokens.get(i + 5),
                        Some(Token {
                            kind: TokenKind::LParen,
                            ..
                        })
                    ) {
                        return Err(PreflightRejection::new(
                            PreflightRejectionKind::ForbiddenConstruct,
                            format!(
                                "aliasing or non-call reference to 'mcp.{server}.{tool}' is forbidden; invoke 'mcp.{server}.{tool}(...)' directly"
                            ),
                            Some(*tool_line),
                            Some(format!("mcp.{server}.{tool}")),
                        ));
                    }

                    let qualified = format!("mcp.{server}.{tool}");
                    check_registry_symbol(registry, &qualified, *tool_line)?;
                    i += 5;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }

    Ok(())
}

fn check_registry_symbol(
    registry: &ToolRegistry,
    qualified: &str,
    line: usize,
) -> Result<(), PreflightRejection> {
    match registry.check_symbol(qualified) {
        SymbolStatus::Allowed => Ok(()),
        SymbolStatus::DeniedByProfile => Err(PreflightRejection::new(
            PreflightRejectionKind::ProfileDenied,
            if qualified == "tools.publishPr" {
                format!(
                    "tool '{qualified}' is not permitted in this session (allowPublishPr is false); \
                     do not retry it — the orchestrator will commit, push, and open the PR from \
                     the worktree and branch in the delivery report"
                )
            } else {
                format!(
                    "tool '{qualified}' is not permitted in a {} session",
                    if registry.is_read_only() {
                        "read-only"
                    } else {
                        "read-write"
                    }
                )
            },
            Some(line),
            Some(qualified.to_string()),
        )),
        SymbolStatus::Unknown => Err(PreflightRejection::new(
            PreflightRejectionKind::UnknownTool,
            format!("tool '{qualified}' is not registered"),
            Some(line),
            Some(qualified.to_string()),
        )),
    }
}

/// Compiles `code` inside an isolated QuickJS context with `JS_EVAL_FLAG_COMPILE_ONLY`
/// (zero execution, zero host bindings).
fn compile_check_quickjs(code: &str) -> Result<(), PreflightRejection> {
    let rt = Runtime::new().map_err(|err| {
        PreflightRejection::new(
            PreflightRejectionKind::SyntaxError,
            format!("failed to initialize QuickJS syntax checker: {err}"),
            None,
            None,
        )
    })?;
    rt.set_memory_limit(crate::SANDBOX_MEMORY_LIMIT_BYTES);
    rt.set_max_stack_size(512 * 1024);

    let ctx =
        Context::custom::<(intrinsic::Eval, intrinsic::RegExpCompiler)>(&rt).map_err(|err| {
            PreflightRejection::new(
                PreflightRejectionKind::SyntaxError,
                format!("failed to initialize QuickJS syntax context: {err}"),
                None,
                None,
            )
        })?;

    // Wrapping in a single-line header shifts original lines by +1 so we can map line numbers back.
    let wrapped = format!("export default async function __workbee_entry__() {{\n{code}\n}}\n");

    ctx.with(
        |ctx| match Module::declare(ctx.clone(), "preflight.mjs", wrapped) {
            Ok(_) => Ok(()),
            Err(err) => {
                let caught = ctx.catch();
                let (msg, line) = if let Some(exc) = caught.into_exception() {
                    extract_exception_details(&exc)
                } else {
                    (err.to_string(), None)
                };
                Err(PreflightRejection::new(
                    PreflightRejectionKind::SyntaxError,
                    msg,
                    line,
                    None,
                ))
            }
        },
    )
}

fn extract_exception_details(exc: &Exception<'_>) -> (String, Option<usize>) {
    let message = exc
        .message()
        .unwrap_or_else(|| "JavaScript syntax error".to_string());
    let line = exc
        .as_object()
        .get::<_, i32>("lineNumber")
        .ok()
        .filter(|&ln| ln > 0)
        .or_else(|| parse_line_from_stack(exc.stack().as_deref()))
        .map(|ln| if ln > 1 { (ln - 1) as usize } else { 1 });
    (message, line)
}

fn parse_line_from_stack(stack: Option<&str>) -> Option<i32> {
    let stack = stack?;
    let marker = "preflight.mjs:";
    let idx = stack.find(marker)?;
    let rest = &stack[idx + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use workbee_core::{PolicyConfig, PolicyEngine};

    fn scout_registry() -> ToolRegistry {
        let dir = tempdir().expect("tempdir");
        let policy =
            PolicyEngine::new(PolicyConfig::scout(dir.path().to_path_buf())).expect("policy");
        ToolRegistry::build(&policy, Vec::new())
    }

    #[test]
    fn allows_valid_top_level_await_and_return_with_comments_and_regex() {
        let reg = scout_registry();
        let script = r#"
            // Comment mentioning globalThis and eval should be ignored.
            /* Multi-line comment: Function("x") tools["bad"] */
            const re = /foo\/bar/gi;
            const file = await tools.readFile({ path: "src/lib.rs" });
            const text = `match=${re.test(file.content)} ratio=${10 / 2}`;
            return { text, tools: "literal key ok" };
        "#;
        run_preflight(script, &reg, crate::MAX_SCRIPT_BYTES).expect("valid script must pass");
    }

    #[test]
    fn rejects_empty_and_oversized_scripts() {
        let reg = scout_registry();
        let err = run_preflight("   \n\t  ", &reg, 1024).expect_err("empty");
        assert_eq!(err.kind, PreflightRejectionKind::EmptyScript);
        assert!(!err.consumes_step);

        let big = "a".repeat(200);
        let err = run_preflight(&big, &reg, 100).expect_err("oversize");
        assert_eq!(
            err.kind,
            PreflightRejectionKind::ScriptTooLarge {
                actual_bytes: 200,
                max_bytes: 100
            }
        );
    }

    #[test]
    fn rejects_nested_template_escapes_and_mcp_aliasing() {
        let reg = scout_registry();
        for bad in [
            r#"const s = `prefix ${tools["readFile"]({ path: "a" })}`;"#,
            r#"const m = mcp; return m;"#,
            r#"return mcp["srv"]["fn"]({});"#,
            r#"const x = {}; return x["constructor"];"#,
            r#"const x = {}; return x.__proto__;"#,
            r#"const f = tools.readFile; return f({ path: "a" });"#,
        ] {
            let err = run_preflight(bad, &reg, crate::MAX_SCRIPT_BYTES)
                .expect_err(&format!("must reject: {bad}"));
            assert_eq!(
                err.kind,
                PreflightRejectionKind::ForbiddenConstruct,
                "{bad}"
            );
        }
    }

    /// `tools.mcp.*` is the most common wrong turn: MCP tools live in their own top-level
    /// namespace, so answering with "invoke 'tools.mcp(...)' directly" would send the model in
    /// circles until it gives up on MCP altogether.
    #[test]
    fn tools_mcp_access_names_the_top_level_mcp_namespace_and_search_tools() {
        let reg = scout_registry();
        for bad in [
            r#"return await tools.mcp.smilework.work_get({ id: "work-1" });"#,
            r#"const t = tools.mcp; return t;"#,
            r#"return await tools.mcp({ server: "smilework" });"#,
        ] {
            let err = run_preflight(bad, &reg, crate::MAX_SCRIPT_BYTES)
                .expect_err(&format!("must reject: {bad}"));
            assert_eq!(err.kind, PreflightRejectionKind::UnknownTool, "{bad}");
            assert_eq!(err.symbol.as_deref(), Some("tools.mcp"), "{bad}");
            assert_eq!(err.line, Some(1), "{bad}");
            assert!(!err.consumes_step, "{bad}");
            assert!(
                !err.message.contains("invoke 'tools.mcp(...)' directly"),
                "{bad}: {}",
                err.message
            );
            assert!(
                err.message.contains("mcp.<server>.<tool>"),
                "{bad}: {}",
                err.message
            );
            assert!(
                err.message.contains("search_tools"),
                "{bad}: {}",
                err.message
            );
        }
    }

    #[test]
    fn reports_syntax_error_line_numbers_mapped_to_original_script() {
        let reg = scout_registry();
        let script = "const a = 1;\nconst b = 2;\nconst c = ;\n";
        let err = run_preflight(script, &reg, crate::MAX_SCRIPT_BYTES).expect_err("syntax");
        assert_eq!(err.kind, PreflightRejectionKind::SyntaxError);
        assert_eq!(err.line, Some(3));
    }
}
