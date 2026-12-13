//! The cold solve's preprocessing, in Rust: what yt-dlp-ejs 0.9.0's `core.min.js` does to a
//! new player version before its first solve (its `preprocessPlayer`), done with oxc's parser and a few text splices instead of
//! meriyah + astring running inside QuickJS.
//!
//! Why: in QuickJS that step parses the 3 MB player into a syntax tree and prints all of it
//! back out. It took 3.1 s and peaked at 205 MB on every new player version (measured
//! 2026-10-13, players 5203c085 and 22cb88bc), and YouTube served three new versions in 15
//! minutes that evening. oxc parses the same player natively, and splicing the original text
//! (instead of printing a new one) skips the printing step.
//!
//! What it does, and so what this does:
//! 1. Find the function the player's code lives in: the only statement is
//!    `(function(){...}).call(...)`, or the second of two is `(function(g){...})(...)`. In the
//!    second form the function's first statement is dropped (`var window=this;`), so the
//!    player sees the stand-in `window` from step 4.
//! 2. Drop that function's expression statements that are neither an assignment, a literal,
//!    nor a call to a prototype helper (`prototype_helpers`).
//! 3. Find every function there whose own body calls `X.y("alr", "yes")`: the player's URL
//!    builder, which applies the `n` and `sig` transforms. Each becomes a candidate solver, and
//!    `_result.n` / `_result.sig` are set to code that tries every candidate and insists they
//!    agree (the template texts below are `core`'s own). `core` also finds a builder whose
//!    strings sit in a table (`t[4]` for `"alr"`); this does not, and a player with no
//!    builder it knows is one it doesn't recognise.
//! 4. Put `core`'s stand-ins for `window`, `document` and friends in front of everything.
//!
//! The answer is checked against `jsc`'s on real players (`prep_matches_jsc`). Anything this
//! doesn't recognise gives `None`, and the solver falls back to `jsc`, which stays the
//! reference: when the `ejs` scripts are updated, this needs the same update.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrowFunctionBody, AssignmentOperator, AssignmentTarget, Expression, FunctionBody,
    MemberExpression, Statement,
};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

/// `core`'s stand-ins for the browser globals the player touches (its `setupNodes`), verbatim.
const PRELUDE: &str = r#"
if (typeof globalThis.XMLHttpRequest === "undefined") {
    globalThis.XMLHttpRequest = { prototype: {} };
}
if (typeof URL === "undefined") {
    globalThis.location = {
        hash: "",
        host: "www.youtube.com",
        hostname: "www.youtube.com",
        href: "https://www.youtube.com/watch?v=yt-dlp-wins",
        origin: "https://www.youtube.com",
        password: "",
        pathname: "/watch",
        port: "",
        protocol: "https:",
        search: "?v=yt-dlp-wins",
        username: "",
    };
} else {
    globalThis.location = new URL("https://www.youtube.com/watch?v=yt-dlp-wins");
}
if (typeof globalThis.document === "undefined") {
    globalThis.document = Object.create(null);
}
if (typeof globalThis.navigator === "undefined") {
    globalThis.navigator = Object.create(null);
}
if (typeof globalThis.self === "undefined") {
    globalThis.self = globalThis;
}
if (typeof globalThis.window === "undefined") {
    globalThis.window = globalThis;
}
globalThis.window.location = globalThis.location;
"#;

/// `core`'s wrapper around one URL builder (its `createSolver`): builds a URL with the challenges, runs
/// the builder's transform, reads the answers back. `{NAME}` is the builder's name.
const BUILDER_CALL: &str = r#"({sig, n}) => {
  const url = ({NAME})("https://youtube.com/watch?v=yt-dlp-wins", "s", sig ? encodeURIComponent(sig) : undefined);
  url.set("n", n);
  const proto = Object.getPrototypeOf(url);
  const keys = Object.keys(proto).concat(Object.getOwnPropertyNames(proto));
  for (const key of keys) {
    if (!["constructor", "set", "get", "clone"].includes(key)) {
      url[key]();
      break;
    }
  }
  const s = url.get("s");
  return {
    sig: s ? decodeURIComponent(s) : null,
    n: url.get("n") ?? null,
  };
}"#;

/// `core`'s "try every candidate, they must agree" function (its `multiTry`). `{LIST}` is the
/// candidates.
const ALL_AGREE: &str = r#"(_input) => {
  const _results = new Set();
  const errors = [];
  for (const _generator of [{LIST}]) {
    try {
      _results.add(_generator(_input));
    } catch (e) {
      errors.push(e);
    }
  }
  if (!_results.size) {
    throw `no solutions: ${errors.join(", ")}`;
  }
  if (_results.size !== 1) {
    throw `invalid solutions: ${[..._results].map(x => JSON.stringify(x)).join(", ")}`;
  }
  return _results.values().next().value;
}"#;

/// How many brackets (`(`, `[`, `{`) may be open at once. Real players stay far below this
/// (their deepest nesting is in the low hundreds); the parser's stack is good for much more.
const MAX_NESTING: usize = 1000;

/// True when more than `limit` brackets are ever open at once. Counts every bracket byte,
/// string and regex contents included: that can only over-count, and an over-count only
/// sends the script to the QuickJS path, which gives the same answers.
fn nests_deeper_than(src: &str, limit: usize) -> bool {
    let mut depth = 0usize;
    for b in src.bytes() {
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// The preprocessed player, as `jsc` would make it (same behaviour, not the same text), or
/// `None` when the player doesn't have the shape `core` expects.
pub fn preprocess(player: &str) -> Option<String> {
    // Before the parser: oxc recurses once per nesting level on this thread's stack (a
    // script nested deeper than the stack is a stack overflow, which ends the whole daemon
    // and not just this call), and its tree grows with the script's size, outside every
    // QuickJS limit. Both are left to the QuickJS path, which has its own limits.
    if player.len() > super::player_js::MAX_PLAYER_SCRIPT || nests_deeper_than(player, MAX_NESTING)
    {
        return None;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, player, SourceType::script())
        .with_options(ParseOptions {
            // meriyah's tree has no parenthesis nodes, and `core`'s shape checks assume that.
            preserve_parens: false,
            ..ParseOptions::default()
        })
        .parse();
    let program = &parsed.program;
    // A syntax error, or anything meriyah would count as an extra statement (it lists
    // directives and a hashbang among them): leave it to `jsc`.
    if !parsed.diagnostics.is_empty()
        || !program.directives.is_empty()
        || program.hashbang.is_some()
    {
        return None;
    }
    let (body, drop_first) = player_function(&program.body)?;
    if player.as_bytes().get(body.span.end as usize - 1) != Some(&b'}') {
        return None;
    }

    // Byte ranges of the original to replace, in order, never overlapping.
    let mut edits: Vec<(Span, String)> = Vec::new();
    let mut statements: &[Statement] = &body.statements;
    if drop_first {
        // `splice(0, 1)` on meriyah's body, where directives come first.
        if let Some(first) = body.directives.first() {
            edits.push((first.span, ";".into()));
        } else {
            let (first, rest) = statements.split_first()?;
            edits.push((first.span(), ";".into()));
            statements = rest;
        }
    }
    let helpers = prototype_helpers(statements)?;
    let mut builders = Vec::new();
    for statement in statements {
        if let Statement::ExpressionStatement(s) = statement
            && !kept_expression(&s.expression, &helpers)
        {
            // `;` rather than nothing: a statement list stays a statement list.
            edits.push((s.span, ";".into()));
            continue;
        }
        if let Some(name) = url_builder(statement) {
            builders.push(name.source_text(player));
        }
    }
    if builders.is_empty() {
        return None;
    }

    let candidates = |kind: &str| -> String {
        let list: Vec<String> = builders
            .iter()
            .map(|name| {
                let call = BUILDER_CALL.replace("{NAME}", name);
                format!("({kind}) => ({call})({{{kind}}}).{kind}")
            })
            .collect();
        ALL_AGREE.replace("{LIST}", &list.join(", "))
    };
    let end = body.span.end - 1;
    edits.push((
        Span::new(end, end),
        format!(
            "\n_result.n = {};\n_result.sig = {};\n",
            candidates("n"),
            candidates("sig")
        ),
    ));

    let mut out = String::with_capacity(PRELUDE.len() + player.len() + 8192);
    out.push_str(PRELUDE);
    let mut at = 0usize;
    for (span, text) in edits {
        out.push_str(&player[at..span.start as usize]);
        out.push_str(&text);
        at = span.end as usize;
    }
    out.push_str(&player[at..]);
    Some(out)
}

/// Step 1: the body of the function the player lives in, and whether its first statement is
/// dropped.
fn player_function<'a>(program: &'a [Statement<'a>]) -> Option<(&'a FunctionBody<'a>, bool)> {
    match program {
        // `(function(){...}).call(this)`.
        [Statement::ExpressionStatement(s)] => {
            let Expression::CallExpression(call) = &s.expression else {
                return None;
            };
            let Expression::FunctionExpression(f) = call.callee.get_member_expr()?.object() else {
                return None;
            };
            Some((f.body.as_deref()?, false))
        }
        // `var _yt_player = {}; (function(g){...})(_yt_player);`
        [_, Statement::ExpressionStatement(s)] => {
            let Expression::CallExpression(call) = &s.expression else {
                return None;
            };
            let Expression::FunctionExpression(f) = &call.callee else {
                return None;
            };
            Some((f.body.as_deref()?, true))
        }
        _ => None,
    }
}

/// A name the way `core`'s `matchesStructure` compares it: node types and names only, so
/// `g.z` and `g[z]` are the same shape (meriyah gives both an `Identifier` property).
#[derive(Debug, PartialEq)]
enum Shape<'a> {
    Id(&'a str),
    Member(Box<Shape<'a>>, Box<Shape<'a>>),
}

/// How deep a name's shape may go. Real helper names are two or three levels (`g.z`); the
/// cap keeps a hostile `a.b.b.b...` chain (one recursion per dot, and `nests_deeper_than`
/// counts only brackets) from overflowing this thread's stack and ending the daemon.
const MAX_SHAPE_DEPTH: usize = 64;

/// The shape of an expression, or `None` for anything that isn't an identifier or a member
/// of one (a call, `this`, a string key, ...), or nests deeper than `MAX_SHAPE_DEPTH`.
fn shape_of<'a>(e: &'a Expression<'a>) -> Option<Shape<'a>> {
    shape_within(e, MAX_SHAPE_DEPTH)
}

fn shape_within<'a>(e: &'a Expression<'a>, depth: usize) -> Option<Shape<'a>> {
    let depth = depth.checked_sub(1)?;
    match e {
        Expression::Identifier(id) => Some(Shape::Id(id.name.as_str())),
        e => member_shape(e.as_member_expression()?, depth),
    }
}

/// The shape of an assignment's left side, as `shape_of`.
fn target_shape<'a>(t: &'a AssignmentTarget<'a>) -> Option<Shape<'a>> {
    match t {
        AssignmentTarget::AssignmentTargetIdentifier(id) => Some(Shape::Id(id.name.as_str())),
        t => member_shape(t.as_member_expression()?, MAX_SHAPE_DEPTH),
    }
}

fn member_shape<'a>(m: &'a MemberExpression<'a>, depth: usize) -> Option<Shape<'a>> {
    let property = match m {
        MemberExpression::StaticMemberExpression(s) => Shape::Id(s.property.name.as_str()),
        MemberExpression::ComputedMemberExpression(c) => shape_within(&c.expression, depth)?,
        MemberExpression::PrivateFieldExpression(_) => return None,
    };
    Some(Shape::Member(
        Box::new(shape_within(m.object(), depth)?),
        Box::new(property),
    ))
}

/// `X.prototype = ...` (or `X[prototype] = ...`, which meriyah gives the same shape).
fn sets_prototype(statement: &Statement<'_>) -> bool {
    let Statement::ExpressionStatement(s) = statement else {
        return false;
    };
    let Expression::AssignmentExpression(a) = &s.expression else {
        return false;
    };
    match &a.left {
        AssignmentTarget::StaticMemberExpression(m) => m.property.name == "prototype",
        AssignmentTarget::ComputedMemberExpression(m) => {
            matches!(&m.expression, Expression::Identifier(id) if id.name == "prototype")
        }
        _ => false,
    }
}

/// Step 2's keep list (`core`'s `findPrototypeHelpers`): the names
/// assigned a function whose own body sets some `X.prototype`, such as the player's
/// inheritance helper `g.z = function (a, b) { a.prototype = Object.create(b.prototype); ...
/// }`. Its top-level calls (`g.z(Sub, Base)`) must stay: player b485e332 and others run `new
/// Sub` at the top level, and without the call `Sub` lacks its base's methods, so the cold
/// solve threw `a.addOnDisposeCallback is not a function` (2026-11-27).
///
/// `None` when a helper's name has no shape (`a[0].z = ...`): `core` pushes `null` for it
/// and throws on any top-level call that reaches that entry, so this hands the whole player
/// to `jsc` rather than copy that.
fn prototype_helpers<'a>(statements: &'a [Statement<'a>]) -> Option<Vec<Shape<'a>>> {
    let mut helpers = Vec::new();
    for statement in statements {
        let Statement::ExpressionStatement(s) = statement else {
            continue;
        };
        let Expression::AssignmentExpression(a) = &s.expression else {
            continue;
        };
        let Expression::FunctionExpression(f) = &a.right else {
            continue;
        };
        let Some(body) = f.body.as_deref() else {
            continue;
        };
        if body.statements.iter().any(sets_prototype) {
            helpers.push(target_shape(&a.left)?);
        }
    }
    Some(helpers)
}

/// Step 2 for one top-level expression statement: kept when it's an assignment, a literal,
/// or a call to one of the prototype helpers.
fn kept_expression(e: &Expression<'_>, helpers: &[Shape<'_>]) -> bool {
    match e {
        Expression::CallExpression(call) => {
            shape_of(&call.callee).is_some_and(|callee| helpers.contains(&callee))
        }
        Expression::AssignmentExpression(_) => true,
        e => e.is_literal(),
    }
}

/// Step 3 for one statement (`core`'s `extract`): the span of the name of the first function it
/// defines whose own body calls `X.y("alr", "yes")`.
fn url_builder(statement: &Statement<'_>) -> Option<Span> {
    let defs: Vec<(Span, &[Statement])> = match statement {
        // `name = function () {...}` (not async).
        Statement::ExpressionStatement(s) => {
            let Expression::AssignmentExpression(a) = &s.expression else {
                return None;
            };
            let Expression::FunctionExpression(f) = &a.right else {
                return None;
            };
            let named = matches!(
                a.left,
                AssignmentTarget::AssignmentTargetIdentifier(_)
                    | AssignmentTarget::StaticMemberExpression(_)
                    | AssignmentTarget::ComputedMemberExpression(_)
                    | AssignmentTarget::PrivateFieldExpression(_)
            );
            if a.operator != AssignmentOperator::Assign || f.r#async || !named {
                return None;
            }
            vec![(a.left.span(), &f.body.as_deref()?.statements)]
        }
        // `function name() {...}` (not async).
        Statement::FunctionDeclaration(f) => {
            if f.r#async {
                return None;
            }
            vec![(f.id.as_ref()?.span, &f.body.as_deref()?.statements)]
        }
        // `var a = function () {...}, b = ...`: once one declarator is a (not async) function
        // expression, `core` looks inside every plainly named one with a block body (not async).
        Statement::VariableDeclaration(v) => {
            let any_function = v
                .declarations
                .iter()
                .any(|d| matches!(&d.init, Some(Expression::FunctionExpression(f)) if !f.r#async));
            if !any_function {
                return None;
            }
            v.declarations
                .iter()
                .filter_map(|d| {
                    if !d.id.is_binding_identifier() {
                        return None;
                    }
                    let statements: &[Statement] = match d.init.as_ref()? {
                        Expression::FunctionExpression(f) if !f.r#async => {
                            &f.body.as_deref()?.statements
                        }
                        Expression::ArrowFunctionExpression(a) if !a.r#async => match &a.body {
                            ArrowFunctionBody::FunctionBody(b) => &b.statements,
                            _ => return None,
                        },
                        _ => return None,
                    };
                    Some((d.id.span(), statements))
                })
                .collect()
        }
        _ => return None,
    };
    defs.into_iter()
        .find(|(_, body)| body.iter().any(is_alr_call))
        .map(|(name, _)| name)
}

/// `X.y("alr", "yes");` (or `X[y](...)`), no optional chaining: the player's URL builder
/// marks its URLs with it.
fn is_alr_call(statement: &Statement<'_>) -> bool {
    let Statement::ExpressionStatement(s) = statement else {
        return false;
    };
    let Expression::CallExpression(call) = &s.expression else {
        return false;
    };
    let Some(member) = call.callee.get_member_expr() else {
        return false;
    };
    let string = |a: &Argument<'_>, want: &str| matches!(a, Argument::StringLiteral(l) if l.value.as_str() == want);
    !call.optional
        && !member.optional()
        && matches!(member.object(), Expression::Identifier(_))
        && call.arguments.len() == 2
        && string(&call.arguments[0], "alr")
        && string(&call.arguments[1], "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny player in the two-statement shape, with one URL builder (an `n` transform that
    /// reverses, a `sig` transform that uppercases) and the statements `core` drops.
    const TINY: &str = r#"var _yt_player = {};
(function (g) {
    var window = this;
    console.log("dropped: not an assignment");
    g.U = function (base, sp, sig) {
        this.q = { n: null, s: sig };
        this.set = function (k, v) { this.q[k] = v; };
        this.get = function (k) { return this.q[k]; };
    };
    g.U.prototype.go = function () {
        if (this.q.n) this.q.n = this.q.n.split("").reverse().join("");
        if (this.q.s) this.q.s = decodeURIComponent(this.q.s).toUpperCase();
    };
    g.mk = function (a, b, c) {
        var u = new g.U(a, b, c);
        u.set("alr", "yes");
        return u;
    };
    function notABuilder() { return 1; }
})(_yt_player);
"#;

    fn run(pre: &str, kind: &str, challenge: &str) -> String {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let code = format!(
                "const _r = {{}}; Function('_result', {})(_r); _r.{kind}({challenge:?})",
                serde_json::to_string(pre).unwrap()
            );
            ctx.eval::<String, _>(code).unwrap()
        })
    }

    #[test]
    fn tiny_player_solves_both_kinds() {
        let pre = preprocess(TINY).unwrap();
        assert!(pre.starts_with(PRELUDE));
        assert!(!pre.contains("console.log"), "dropped statement");
        assert!(
            !pre.contains("var window = this"),
            "first statement dropped"
        );
        assert!(
            pre.contains("const url = (g.mk)(\"https://youtube.com"),
            "{pre}"
        );
        assert_eq!(run(&pre, "n", "abc"), "cba");
        assert_eq!(run(&pre, "sig", "x/y"), "X/Y");
    }

    /// The shape that broke player b485e332 (2026-11-27): an inheritance helper, a top-level
    /// call to it, and a top-level `new` of the subclass that needs the base's method. Step
    /// 2 used to drop the call, so `new Sub` threw before any solver was set.
    #[test]
    fn inheritance_calls_survive_step_2() {
        let player = r#"var _yt_player = {};
(function (g) {
    var window = this;
    g.z = function (a, b) {
        a.prototype = Object.create(b.prototype);
        a.prototype.constructor = a;
    };
    g.Q = function () {};
    g.Q.prototype.hello = function () { return 1; };
    var Sub = function () { g.Q.call(this); this.v = this.hello(); };
    g.z(Sub, g.Q);
    g.other(Sub);
    console.log("dropped");
    var made = new Sub;
    g.mk = function (a, b, c) {
        var q = { n: null };
        q.set = function (k, v) { if (k === "n") q.n = v.split("").reverse().join(""); };
        q.get = function (k) { return q[k]; };
        q.set("alr", "yes");
        return q;
    };
})(_yt_player);
"#;
        let pre = preprocess(player).unwrap();
        assert!(pre.contains("g.z(Sub, g.Q);"), "the helper call is kept");
        assert!(
            !pre.contains("g.other(Sub)"),
            "other calls are still dropped"
        );
        assert!(!pre.contains("console.log"));
        assert_eq!(run(&pre, "n", "abc"), "cba");
    }

    /// A helper whose name has no shape makes `core` throw, so prep leaves it to `jsc`.
    #[test]
    fn an_unshaped_helper_name_is_left_to_jsc() {
        let player = "(function () { g = {}; a[0].z = function (s, b) { s.prototype = b; }; g.f(1); g.mk = function (a) { a.x(\"alr\", \"yes\"); }; }).call(this);";
        assert!(preprocess(player).is_none());
    }

    /// Which top-level calls step 2 keeps, by how the helper and the call are named: the
    /// same rules as `core`'s `matchesStructure` (types and names only).
    #[test]
    fn helper_calls_match_by_shape() {
        let kept = |define: &str, call: &str| {
            let player = format!(
                "(function () {{ g = {{}}; {define} = function (a, b) {{ a.prototype = b; }}; {call}; g.mk = function (a) {{ a.x(\"alr\", \"yes\"); }}; }}).call(this);"
            );
            preprocess(&player).unwrap().contains(&format!("{call};"))
        };
        assert!(kept("g.z", "g.z(S, B)"));
        assert!(
            kept("g[z]", "g.z(S, B)"),
            "g[z] and g.z are one shape in meriyah"
        );
        assert!(kept("g.z", "g[z](S, B)"));
        assert!(kept("z", "z(S, B)"));
        assert!(kept("g.a.z", "g.a.z(S, B)"));
        assert!(
            !kept("g.z", "g[\"z\"](S, B)"),
            "a string key is a Literal, not a name"
        );
        assert!(!kept("g.z", "g.y(S, B)"));
        assert!(!kept("g.z", "z(S, B)"));
        // Helper detection: `X[prototype] = ` counts, `X["prototype"] = ` does not.
        let helper = |set: &str| {
            let player = format!(
                "(function () {{ g = {{}}; g.z = function (a, b) {{ {set}; }}; g.z(S, B); g.mk = function (a) {{ a.x(\"alr\", \"yes\"); }}; }}).call(this);"
            );
            preprocess(&player).unwrap().contains("g.z(S, B);")
        };
        assert!(helper("a.prototype = b"));
        assert!(helper("a[prototype] = b"));
        assert!(!helper("a[\"prototype\"] = b"));
        assert!(
            !helper("if (b) a.prototype = b"),
            "only the body's own statements count"
        );
    }

    /// A member chain far deeper than any real name has no shape, and doesn't recurse once
    /// per dot (that would overflow the stack and end the daemon).
    #[test]
    fn a_very_long_member_chain_is_dropped_not_followed() {
        let chain = format!("a{}", ".b".repeat(200_000));
        let player = format!(
            "(function () {{ g = {{}}; g.z = function (a, b) {{ a.prototype = b; }}; {chain}(1); g.mk = function (a) {{ a.x(\"alr\", \"yes\"); }}; }}).call(this);"
        );
        let pre = preprocess(&player).unwrap();
        assert!(!pre.contains(".b.b.b"));
    }

    #[test]
    fn one_statement_shape_keeps_its_first_statement() {
        let player = "(function () { var keep = 1; g = {}; g.mk = function (a) { a.x(\"alr\", \"yes\"); }; }).call(this);";
        let pre = preprocess(player).unwrap();
        assert!(pre.contains("var keep = 1;"));
        assert!(pre.contains("(g.mk)(\"https://youtube.com"));
    }

    #[test]
    fn builder_detection_follows_core() {
        let found = |src: &str| -> Vec<String> {
            let player = format!("var p = {{}};\n(function (g) {{ var w = this; {src} }})(p);");
            let Some(pre) = preprocess(&player) else {
                return Vec::new(); // no builder: left to `jsc`
            };
            let mut names = Vec::new();
            for line in pre.lines() {
                if let Some(rest) = line.trim().strip_prefix("const url = (")
                    && let Some((name, _)) = rest.split_once(")(\"https")
                {
                    names.push(name.to_string());
                }
            }
            // Each builder is listed twice: once for `n`, once for `sig`.
            names.truncate(names.len() / 2);
            names
        };
        let alr = r#"u.set("alr", "yes");"#;
        assert_eq!(found(&format!("g.a = function () {{ {alr} }};")), ["g.a"]);
        assert_eq!(found(&format!("function b() {{ {alr} }}")), ["b"]);
        assert_eq!(
            found(&format!("var c = 1, d = function () {{ {alr} }};")),
            ["d"]
        );
        // An arrow in a declaration counts once a function expression is there too.
        assert_eq!(
            found(&format!("var e = () => {{ {alr} }}, f = function () {{}};")),
            ["e"]
        );
        // Not builders: async, nested deeper, optional call, other strings, `+=`.
        assert!(found(&format!("g.h = async function () {{ {alr} }};")).is_empty());
        assert!(
            found(&format!(
                "var m = async () => {{ {alr} }}, [o] = function () {{ {alr} }};"
            ))
            .is_empty()
        );
        assert!(found(&format!("g.i = function () {{ if (1) {{ {alr} }} }};")).is_empty());
        assert!(found(r#"g.j = function () { u.set?.("alr", "yes"); };"#).is_empty());
        assert!(found(r#"g.k = function () { u.set("alr", "no"); };"#).is_empty());
        assert!(found(&format!("g.l += function () {{ {alr} }};")).is_empty());
    }

    #[test]
    fn unexpected_shapes_are_left_to_jsc() {
        assert!(preprocess("var a = 1; var b = 2; var c = 3;").is_none());
        assert!(preprocess("(function () {").is_none(), "syntax error");
        assert!(preprocess("\"use strict\"; (function () {})();").is_none());
        assert!(preprocess("f();").is_none());
    }

    /// `[[[[ ... ]]]]` nested `depth` deep, inside the usual wrapper shape so the parser
    /// reaches the deep part.
    fn nested(depth: usize) -> String {
        let mut s = String::from("var p = {};\n(function (g) {\n var w = this; g.x = ");
        s.push_str(&"[".repeat(depth));
        s.push_str(&"]".repeat(depth));
        s.push_str(";\n})(p);\n");
        s
    }

    /// Child side of `a_deeply_nested_player_is_left_to_the_js_path`: the prep on a thread
    /// with the solver thread's stack. Does nothing unless the parent asks.
    #[test]
    fn child_prep_deep_nesting() {
        if std::env::var_os("YTMFAST_PREP_CHILD").is_none() {
            return;
        }
        let src = nested(2_000_000);
        assert!(src.len() < crate::net::MAX_ANSWER);
        let t = std::thread::Builder::new()
            .stack_size(super::super::THREAD_STACK)
            .spawn(move || preprocess(&src).is_none())
            .unwrap();
        assert!(
            t.join().unwrap(),
            "a script this deep must be left to the JS path"
        );
    }

    /// A script nested deeper than the thread's stack would overflow the native stack: a
    /// SIGSEGV, not a panic, so it would end the whole daemon (and a cached copy would end it
    /// again at every restart). Run in a child process, from a copy named `omarchy-crash-*` so
    /// the crash watcher stays quiet.
    #[test]
    fn a_deeply_nested_player_is_left_to_the_js_path() {
        use std::os::unix::process::ExitStatusExt;
        if std::env::var_os("YTMFAST_PREP_CHILD").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("omarchy-crash-ytmfast");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        let status = std::process::Command::new(&copy)
            .args([
                "--exact",
                "solver::prep::tests::child_prep_deep_nesting",
                "--nocapture",
            ])
            .env("YTMFAST_PREP_CHILD", "1")
            .status()
            .unwrap();
        assert!(
            status.signal().is_none() && status.success(),
            "the child ended with {status:?}"
        );
    }

    #[test]
    fn a_script_over_the_size_cap_is_left_to_the_js_path() {
        let mut s = String::from("var p = {};\n(function (g) {\n var w = this; g.x = [");
        s.push_str(&"0,".repeat(super::super::player_js::MAX_PLAYER_SCRIPT / 2));
        s.push_str("];\n})(p);\n");
        assert!(s.len() > super::super::player_js::MAX_PLAYER_SCRIPT);
        assert!(preprocess(&s).is_none());
    }

    #[test]
    fn ordinary_nesting_still_prepares() {
        // The scan counts brackets, so it must not mistake a real player's nesting for an attack.
        let mut s = String::from(TINY);
        s = s.replace(
            "var window = this;",
            &format!(
                "var window = this; var deep = {}1{};",
                "[".repeat(200),
                "]".repeat(200)
            ),
        );
        assert!(preprocess(&s).is_some());
    }
}
