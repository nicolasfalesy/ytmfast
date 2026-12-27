//! The scripts in QuickJS: the only code here that runs what YouTube sent. It runs in a process of
//! its own (`child`).

use std::collections::HashMap;

use rquickjs::context::intrinsic;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Object, Runtime};

use super::child::Call;
use super::{Answers, Requests};

/// What `core` finds in a bigger runtime, given the way yt-dlp's `ejs.py` gives it: `require`
/// for the two libraries, and `structuredClone` for plain syntax tree nodes (QuickJS has
/// none). `core` calls `require` only while it loads, so it is taken away again after that
/// (`Js::new`): a player never sees one.
pub(super) const SHIM_JS: &str = r#"
globalThis.require = name => {
    const found = lib.lib[name];
    if (!found) throw `Missing library: ${name}`;
    return found;
};
globalThis.structuredClone ??= x => JSON.parse(JSON.stringify(x));
"#;

/// Keeps one preprocessed player run, for the warm calls (see the module docs of `solver`). `load`
/// and the answer shape mirror `core.min.js` 0.9.0's own `preprocessed` branch: run the player with
/// a `_result` object, then answer each request with `_result[type]`, errors as `{type:
/// "error"}`. Recheck both when the `ejs` scripts are updated; `quickjs_matches_deno`
/// compares these answers with yt-dlp's.
const GLUE_JS: &str = r#"
var __ytmfast = (() => {
    let fns = null;
    return {
        load(player) {
            fns = null;
            const r = { n: null, sig: null };
            Function("_result", player)(r);
            fns = r;
        },
        answer(requests) {
            return {
                type: "result",
                responses: requests.map(q => {
                    const f = fns[q.type];
                    if (!f) return { type: "error", error: `Failed to extract ${q.type} function` };
                    try {
                        return { type: "result", data: Object.fromEntries(q.challenges.map(c => [c, f(c)])) };
                    } catch (e) {
                        return { type: "error", error: e instanceof Error ? `${e.message}\n${e.stack}` : `${e}` };
                    }
                }),
            };
        },
    };
})();
"#;

/// The spec's memory limit: a script that hogs memory gets an error, not the machine's.
const MEMORY_LIMIT: usize = 64 << 20;
/// A wider one for `Call::Player` (the `lib` parser builds a syntax tree of the 3 MB script and
/// prints it back out). Measured on player 8ab5c328 (2026-10-04, release build): it needs between
/// 176 and 192 MiB. With 64 MiB it never finishes.
const COLD_MEMORY_LIMIT: usize = 256 << 20;
/// QuickJS's own stack limit, and the thread's (with room to spare for the Rust frames). The
/// `lib` parser is recursive and the player script nests deeply; QuickJS's 1 MiB default is
/// close to what the 3 MB player needs.
const JS_STACK: usize = 4 << 20;
pub(super) const THREAD_STACK: usize = 16 << 20;

/// What a call came to: the answers, with the preprocessed player when it made one, or what a
/// script threw (its own words, uncut).
pub(super) type Outcome = Result<(Vec<Answers>, String), String>;

/// One QuickJS runtime with `lib` and `core` loaded.
pub(super) struct Js {
    // Field order is drop order: the context goes before its runtime.
    ctx: Context,
    pub(super) rt: Runtime,
}

impl Js {
    pub(super) fn new(lib: &str, core: &str) -> Result<Js, String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(MEMORY_LIMIT);
        rt.set_max_stack_size(JS_STACK);
        // The base objects (Object, Array, String, Function, Error, Math, ...) plus what the
        // scripts use: the player builds RegExps and Maps, `core` calls `Function(...)` on the
        // preprocessed player (Eval), and `lib` and the player use JSON, Date and typed
        // arrays. Promise is not used by the scripts but must be there: without it an async
        // function or `import()` leaves QuickJS half-built objects that make freeing the
        // runtime abort (seen in the sandbox test). Left out: Proxy, WeakRef, Performance,
        // DOMException.
        let ctx = Context::custom::<(
            intrinsic::Eval,
            intrinsic::RegExpCompiler,
            intrinsic::RegExp,
            intrinsic::Json,
            intrinsic::MapSet,
            intrinsic::Date,
            intrinsic::TypedArrays,
            intrinsic::Promise,
        )>(&rt)
        .map_err(|e| e.to_string())?;
        ctx.with(|ctx| {
            for script in [lib, SHIM_JS, core, "delete globalThis.require;", GLUE_JS] {
                ctx.eval::<(), _>(script)
                    .catch(&ctx)
                    .map_err(|e| caught(&e))?;
            }
            Ok::<(), String>(())
        })?;
        Ok(Js { ctx, rt })
    }

    /// Runs one call; `text` is the script it works on.
    pub(super) fn run(&self, call: &Call, text: &str) -> Outcome {
        match call {
            Call::Load => self.load(text).map(|()| Default::default()),
            Call::Answer(requests) => self.answer(requests),
            Call::Player(requests) => {
                self.rt.set_memory_limit(COLD_MEMORY_LIMIT);
                let outcome = self.jsc(text, requests);
                self.rt.set_memory_limit(MEMORY_LIMIT);
                outcome
            }
            #[cfg(test)]
            Call::Eval => self.with(|ctx| Ok(Ok((Vec::new(), ctx.eval(text)?)))),
        }
    }

    /// Runs the work a script left for later (promise callbacks, a dynamic `import()`, which fails:
    /// there is no module loader). The scripts leave none today; without this, a player that does
    /// would pile it up over the songs, and QuickJS aborts on a runtime freed with work in its
    /// queue.
    pub(super) fn finish_jobs(&self) {
        while self.rt.is_job_pending() {
            // It stops at a job that fails, which is over then: on with the rest.
            let _ = self.ctx.with(|ctx| ctx.drain_jobs());
        }
    }

    /// Runs `f`, with whatever a script throws in it as the error.
    fn with<R>(
        &self,
        f: impl FnOnce(&Ctx<'_>) -> rquickjs::Result<Result<R, String>>,
    ) -> Result<R, String> {
        self.ctx
            .with(|ctx| f(&ctx).catch(&ctx).map_err(|e| caught(&e))?)
    }

    /// The whole player through `core`'s own entry point, `jsc`.
    fn jsc(&self, player: &str, requests: &Requests) -> Outcome {
        self.with(|ctx| {
            // Built as JS values, not JSON text spliced into source: the player is 3 MB and
            // would otherwise be escaped, then parsed, then copied again.
            let data = Object::new(ctx.clone())?;
            data.set("type", "player")?;
            data.set("player", player)?;
            data.set("output_preprocessed", true)?;
            data.set("requests", requests_value(ctx, requests)?)?;
            let jsc: Object = ctx.globals().get("jsc")?;
            let solve: Function = jsc.get("default")?;
            let out: Object = solve.call((data,))?;
            read_output(&out, requests)
        })
    }

    /// Runs the preprocessed player once and keeps its two functions (`GLUE_JS`).
    fn load(&self, preprocessed: &str) -> Result<(), String> {
        self.with(|ctx| {
            let glue: Object = ctx.globals().get("__ytmfast")?;
            let load: Function = glue.get("load")?;
            load.call::<_, ()>((preprocessed,))?;
            Ok(Ok(()))
        })
    }

    /// Answers `requests` with the kept player's functions, in `jsc`'s answer shape.
    fn answer(&self, requests: &Requests) -> Outcome {
        self.with(|ctx| {
            let glue: Object = ctx.globals().get("__ytmfast")?;
            let answer: Function = glue.get("answer")?;
            let out: Object = answer.call((requests_value(ctx, requests)?,))?;
            read_output(&out, requests)
        })
    }
}

/// `requests` as the `jsc` protocol's `[{type, challenges}]`.
fn requests_value<'js>(
    ctx: &Ctx<'js>,
    requests: &Requests,
) -> rquickjs::Result<rquickjs::Array<'js>> {
    let reqs = rquickjs::Array::new(ctx.clone())?;
    for (i, (kind, challenges)) in requests.iter().enumerate() {
        let r = Object::new(ctx.clone())?;
        r.set("type", kind.as_str())?;
        r.set("challenges", challenges.clone())?;
        reqs.set(i, r)?;
    }
    Ok(reqs)
}

/// Reads `jsc`'s answer: `{type: "result", preprocessed_player?, responses: [{type:
/// "result", data: {challenge: answer}} | {type: "error", error}]}` or `{type: "error",
/// error}`. The protocol's own errors come back as `Ok(Err(..))`; only JS faults are
/// `rquickjs` errors.
fn read_output(out: &Object<'_>, requests: &Requests) -> rquickjs::Result<Outcome> {
    let failed = |of: &Object<'_>| {
        let msg: Option<String> = of.get("error").ok().flatten();
        Ok(Err(msg.unwrap_or_else(|| "no result".into())))
    };
    let kind: Option<String> = out.get("type")?;
    if kind.as_deref() != Some("result") {
        return failed(out);
    }
    let preprocessed_player: Option<String> = out.get("preprocessed_player")?;
    let responses: Vec<Object> = out.get("responses")?;
    if responses.len() != requests.len() {
        return Ok(Err("wrong number of answers".into()));
    }
    let mut answers = Vec::with_capacity(requests.len());
    for (resp, (_, challenges)) in responses.iter().zip(requests) {
        let kind: Option<String> = resp.get("type")?;
        if kind.as_deref() != Some("result") {
            return failed(resp);
        }
        // `Option` values: the sig function answers `null` when it can't solve one.
        let data: HashMap<String, Option<String>> = resp.get("data")?;
        let mut solved = Answers::with_capacity(challenges.len());
        for c in challenges {
            match data.get(c) {
                Some(Some(a)) => {
                    solved.insert(c.clone(), a.clone());
                }
                _ => return Ok(Err("a challenge was left unanswered".into())),
            }
        }
        answers.push(solved);
    }
    Ok(Ok((answers, preprocessed_player.unwrap_or_default())))
}

/// What a script threw, in words.
fn caught(e: &CaughtError<'_>) -> String {
    match e {
        CaughtError::Exception(ex) => ex.message().unwrap_or_default(),
        // QuickJS throws `null` when it runs out of memory so badly it can't even build the
        // error object (seen with the memory limit set below what a cold solve needs).
        CaughtError::Value(v) if v.is_null() => "out of memory".into(),
        // A thrown non-Error (core throws template strings): its `String(...)` form.
        CaughtError::Value(v) => v
            .get::<rquickjs::convert::Coerced<String>>()
            .map(|c| c.0)
            .unwrap_or_else(|_| format!("a script threw a {}", v.type_name())),
        CaughtError::Error(e) => e.to_string(),
    }
}
