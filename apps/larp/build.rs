//! Exports the two data symbols the D3D12 loader reads to pick the Agility
//! SDK's runtime (`src/agility.rs`), and compiles the replacement shaders.
//!
//! The replacement shaders (`shaders/replace/`, its `README.md`) are loaded
//! by the layer from `target/shader-replace/`, compiled. They are compiled
//! here so that no build of the program leaves them out or behind their
//! sources: each `<16 hex>.<stage>.hlsl` into `<16 hex>.<stage>.dxil` when
//! that is missing or older than the source, any include (`*.hlsli`, `*.h`
//! under `shaders/`), or the compiler; and a `.views` or `.interface` file
//! beside a source of the same name is copied beside the output. A file that fails,
//! is misnamed, or names no source, and a subdirectory under
//! `shaders/replace`, fails the build.
//!
//! The compiler is dxc: the one `DXC` names, else on a Windows host the
//! newest of the Windows Kits, else `dxc` on the path: the file `PATH` (with
//! `PATHEXT` on Windows) gives for it, as for a bare name in `DXC`
//! (`build_support/dxc_path.rs`). Flags: `-O3` (dxc's
//! default, stated); validation on, which also writes the container's hash
//! (native D3D12 refuses a container without one outside developer mode);
//! `-Qstrip_reflect` drops the reflection part, which no runtime reads;
//! `-Qstrip_debug` defensively ensures no debug container section is emitted
//! (without `-Zi`/`-Zs`, current SDK 10.0.26100 emits none, keeping `.dxil`
//! outputs byte-for-byte identical).
//!
//! The script runs again when anything under `shaders/` changes, when the
//! resolved dxc.exe does (with `DXC`, and `PATH` and `PATHEXT` when the
//! compiler is found by them; one that is no file cannot be watched, and the
//! build warns), and when the output folder does: a compiled file
//! taken out of it (to see a fault go with a replacement) is put back by the
//! next build. A build that wrote into that folder is therefore followed by
//! one more run of the script, which writes nothing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// The commit the program is built from, for the first line of its log
/// (`src/header.rs`): `LARP_COMMIT` where the build sets it (a source
/// archive has no repository), else what git says of the checkout, with
/// `-dirty` when tracked files differ from it. "unknown" without either.
fn source_commit() {
    println!("cargo:rerun-if-env-changed=LARP_COMMIT");
    println!("cargo:rerun-if-env-changed=LARP_BUILD");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
    };
    // A commit or a checkout moves HEAD's log (a linked worktree has its own).
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let commit = std::env::var("LARP_COMMIT").ok().filter(|c| !c.trim().is_empty()).or_else(|| {
        let commit = git(&["rev-parse", "--short=12", "HEAD"])?;
        let dirty = Command::new("git").args(["diff", "--quiet", "HEAD"]).status().is_ok_and(|s| !s.success());
        Some(if dirty { format!("{commit}-dirty") } else { commit })
    });
    let commit = commit.unwrap_or_else(|| "unknown".to_owned());
    let commit: String = commit.trim().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')).collect();
    println!("cargo:rustc-env=LARP_COMMIT_BUILT={commit}");
}

#[path = "build_support/shader_sources.rs"]
mod shader_sources;
#[path = "build_support/dxc_path.rs"]
mod dxc_path;
use shader_sources::source_files;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    source_commit();
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        // A `winmm.dll` proxy beside the program is loaded by `mods::load_all`,
        // not while Windows starts the process: mods that read the host's
        // name then see `LARP_HOST_NAME` (`src/host_name.rs`).
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winmm.dll");
        // Windows reads `D3D12SDKVersion` when `d3d12.dll` is loaded: on
        // its first use, after `agility::choose` set it in `main`.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    replacements();
}

/// A replacement's stage names and dxc's target profiles.
const STAGES: [(&str, &str); 4] = [("compute", "cs_6_6"), ("pixel", "ps_6_6"), ("vertex", "vs_6_6"), ("mesh", "ms_6_6")];

/// The target profile of a file named `<16 hex>.<stage>` (without its
/// extension); `None` for any other name.
fn profile(name: &str) -> Option<&'static str> {
    let (hash, stage) = name.split_once('.')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    STAGES.iter().find(|(s, _)| *s == stage).map(|(_, p)| *p)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Walks `dir` for the shaders' inputs: a rerun line for every file the
/// compile reads (sources, includes, and the `.views`/`.interface` copies),
/// and the newest include's modification time, since every `.hlsl` output
/// depends on any include.
fn shader_inputs(dir: &Path, newest: &mut Option<SystemTime>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            shader_inputs(&path, newest);
            continue;
        }
        let Some(kind) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(kind, "hlsl" | "hlsli" | "h" | "views" | "interface") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        if matches!(kind, "hlsli" | "h") {
            *newest = (*newest).max(modified(&path));
        }
    }
}

/// The compiler: a file's path wherever one can be told, so that it is
/// watched (`replacements`) and the file watched is the file run.
fn dxc() -> PathBuf {
    let named = std::env::var_os("DXC").filter(|d| !d.is_empty());
    if let Some(named) = &named
        && !dxc_path::is_bare(named)
    {
        return named.into();
    }
    if cfg!(windows) && named.is_none() {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(kits)
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("x64").join("dxc.exe"))
            .filter(|exe| exe.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return newest;
        }
    }
    // A bare name (`DXC=dxc`, or no `DXC` and no Windows Kits) is looked for
    // on the path here, not left to the system when dxc is started: cargo
    // watches files, so only a file found now can be watched, and a path
    // that changes gives another one.
    println!("cargo:rerun-if-env-changed=PATH");
    println!("cargo:rerun-if-env-changed=PATHEXT");
    let name = named.unwrap_or_else(|| "dxc".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pathext = cfg!(windows).then(|| std::env::var("PATHEXT").unwrap_or_default());
    dxc_path::on_path(&name, &path, pathext.as_deref(), Path::is_file).unwrap_or_else(|| name.into())
}

/// One file compiled; written beside the output and renamed, so a reader
/// never sees half a file, and on failure the old output stays.
fn compile(
    dxc: &Path,
    from: &Path,
    to: &Path,
    profile: &str,
    heap_size: Option<u32>,
    opt_flag: &str,
) -> Result<(), String> {
    let part = to.with_extension("dxil.part");
    let mut command = Command::new(dxc);
    command.args(["-nologo", "-T", profile, "-E", "main", "-HV", "2021", opt_flag, "-Qstrip_reflect", "-Qstrip_debug"]);
    if let Some(size) = heap_size {
        // No -validator-version pin: dxc 1.8 (the current Windows SDK) rejects
        // 1.9, and the DXIL it emits is what every existing replacement uses.
        command.arg(format!("-DLARP_VIEW_HEAP_SIZE={size}u"));
    }
    let run = command
        .arg(from)
        .arg("-Fo")
        .arg(&part)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if !run.status.success() {
        return Err(format!("{}:\n{}", from.display(), String::from_utf8_lossy(&run.stderr)));
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// How many dxc runs go at once. Large sources need no serial pass: dxc peaks
/// near 260 MB on the largest (3 MiB) source and near 110 MB on
/// `191ecaed66eea3b1`, so the default four workers stay near 1 GB. (#249 is the
/// driver's compiler at runtime, not dxc.)
fn parallel_jobs() -> usize {
    if let Ok(val) = std::env::var("LARP_DXC_JOBS")
        && let Ok(n) = val.trim().parse::<usize>()
    {
        return n.clamp(1, 16);
    }
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

const INTEL_RAYQUERY_GUARDS_HEADER: &str = r#"#ifndef LARP_INTEL_RAYQUERY_GUARDS_INCLUDED
#define LARP_INTEL_RAYQUERY_GUARDS_INCLUDED

// Per the D3D12 DXR 1.1 specification, hit-only Committed*() getters are
// undefined when CommittedStatus() == COMMITTED_NOTHING. On Windows Intel Xe2
// (`igc-default64.dll`), they dereference `MemHit` leaf/instance GPU pointers
// and hang the EU (`0x887A0006`) on ray misses unless guarded by `[branch]`.
template<uint F> uint larp_rq_CommittedInstanceIndex(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedInstanceIndex(); return 0u; }
template<uint F> uint larp_rq_CommittedInstanceID(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedInstanceID(); return 0u; }
template<uint F> uint larp_rq_CommittedInstanceContributionToHitGroupIndex(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedInstanceContributionToHitGroupIndex(); return 0u; }
template<uint F> uint larp_rq_CommittedGeometryIndex(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedGeometryIndex(); return 0u; }
template<uint F> uint larp_rq_CommittedPrimitiveIndex(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedPrimitiveIndex(); return 0u; }
template<uint F> bool larp_rq_CommittedTriangleFrontFace(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedTriangleFrontFace(); return false; }
template<uint F> float2 larp_rq_CommittedTriangleBarycentrics(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedTriangleBarycentrics(); return float2(0.0f, 0.0f); }
template<uint F> float3x4 larp_rq_CommittedObjectToWorld3x4(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedObjectToWorld3x4(); return (float3x4)0; }
template<uint F> float3x4 larp_rq_CommittedWorldToObject3x4(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedWorldToObject3x4(); return (float3x4)0; }
template<uint F> float3 larp_rq_CommittedObjectRayOrigin(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedObjectRayOrigin(); return float3(0.0f, 0.0f, 0.0f); }
template<uint F> float3 larp_rq_CommittedObjectRayDirection(inout RayQuery<F> q) { [branch] if (q.CommittedStatus() != COMMITTED_NOTHING) return q.CommittedObjectRayDirection(); return float3(0.0f, 0.0f, 0.0f); }

#endif
"#;

const HIT_ONLY_COMMITTED_GETTERS: &[&str] = &[
    "CommittedInstanceContributionToHitGroupIndex",
    "CommittedTriangleBarycentrics",
    "CommittedTriangleFrontFace",
    "CommittedObjectRayDirection",
    "CommittedObjectToWorld3x4",
    "CommittedWorldToObject3x4",
    "CommittedObjectRayOrigin",
    "CommittedPrimitiveIndex",
    "CommittedGeometryIndex",
    "CommittedInstanceIndex",
    "CommittedInstanceID",
];

fn match_hit_guard_if(code: &str) -> Option<&str> {
    let mut s = code.trim();
    if let Some(rest) = s.strip_prefix("[branch]") {
        s = rest.trim_start();
    }
    s = s.strip_suffix('{').unwrap_or(s).trim_end();
    let inner = s.strip_prefix("if")?.trim_start().strip_prefix('(')?.strip_suffix(')')?.trim();
    let dot = inner.find(".CommittedStatus()")?;
    let rq = inner[..dot].trim();
    if rq.is_empty() || !rq.bytes().all(is_ident_byte) || rq.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let cond = inner[dot + ".CommittedStatus()".len()..].trim();
    let compact: String = cond.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    matches!(
        compact.as_str(),
        "==COMMITTED_TRIANGLE_HIT" | "==1u" | "!=COMMITTED_NOTHING" | "!=0u"
    )
    .then_some(rq)
}

struct DeclCall {
    indent: String,
    ty: String,
    var: String,
    rq: String,
    getter: &'static str,
    comment: String,
}

fn default_init_for_hlsl_type(ty: &str) -> Option<&'static str> {
    match ty {
        "bool" => Some("false"),
        "uint" => Some("0u"),
        "int" => Some("0"),
        "float" => Some("0.0f"),
        "float2" => Some("float2(0.0f, 0.0f)"),
        "float3" => Some("float3(0.0f, 0.0f, 0.0f)"),
        "float4" => Some("float4(0.0f, 0.0f, 0.0f, 0.0f)"),
        "float3x4" => Some("(float3x4)0"),
        "float4x3" => Some("(float4x3)0"),
        _ => None,
    }
}

fn parse_simple_committed_decl(code: &str, comment: &str) -> Option<DeclCall> {
    let indent_len = code.len() - code.trim_start().len();
    let indent = code[..indent_len].to_owned();
    let trimmed = code.trim();
    let before_semi = trimmed.strip_suffix(';')?.trim_end();
    let (lhs, rhs) = before_semi.split_once('=')?;
    let mut lhs_parts = lhs.split_whitespace();
    let ty = lhs_parts.next()?;
    let var = lhs_parts.next()?;
    if lhs_parts.next().is_some() || default_init_for_hlsl_type(ty).is_none() {
        return None;
    }
    if !var.bytes().all(is_ident_byte) || var.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let rhs = rhs.trim();
    let dot = rhs.find('.')?;
    let rq = &rhs[..dot];
    if rq.is_empty() || !rq.bytes().all(is_ident_byte) || rq.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let call = rhs[dot + 1..].trim();
    let getter = HIT_ONLY_COMMITTED_GETTERS.iter().copied().find(|g| {
        call.strip_prefix(g).is_some_and(|r| r.trim() == "()")
    })?;
    Some(DeclCall {
        indent,
        ty: ty.to_owned(),
        var: var.to_owned(),
        rq: rq.to_owned(),
        getter,
        comment: comment.to_owned(),
    })
}

fn flush_coalesced_decls(out: &mut String, batch: &mut Vec<DeclCall>) {
    if batch.is_empty() {
        return;
    }
    if batch.len() == 1 {
        let d = batch.pop().unwrap();
        out.push_str(&format!(
            "{}{} {} = larp_rq_{}({});{}\n",
            d.indent, d.ty, d.var, d.getter, d.rq, d.comment
        ));
        return;
    }
    let indent = batch[0].indent.clone();
    let rq = batch[0].rq.clone();
    for d in batch.iter() {
        let init = default_init_for_hlsl_type(&d.ty).expect("checked");
        out.push_str(&format!("{}{} {} = {};\n", d.indent, d.ty, d.var, init));
    }
    out.push_str(&format!(
        "{indent}[branch] if ({rq}.CommittedStatus() != COMMITTED_NOTHING)\n{indent}{{\n"
    ));
    for d in batch.drain(..) {
        out.push_str(&format!(
            "{indent}    {} = {}.{}();{}\n",
            d.var, d.rq, d.getter, d.comment
        ));
    }
    out.push_str(&format!("{indent}}}\n"));
}

fn has_unguarded_in_code(code: &str, guarded_stack: &[(usize, String)]) -> bool {
    if !code.contains(".Committed") {
        return false;
    }
    let bytes = code.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel_dot) = code[cursor..].find(".Committed") {
        let dot = cursor + rel_dot;
        let after_dot = &code[dot + 1..];
        let matched = HIT_ONLY_COMMITTED_GETTERS.iter().copied().find(|getter| {
            after_dot
                .strip_prefix(getter)
                .is_some_and(|rest| rest.trim_start().starts_with("()"))
        });
        let Some(getter) = matched else {
            cursor = dot + 10;
            continue;
        };
        let mut ident_start = dot;
        while ident_start > cursor && is_ident_byte(bytes[ident_start - 1]) {
            ident_start -= 1;
        }
        if ident_start < dot && !bytes[ident_start].is_ascii_digit() {
            let rq = &code[ident_start..dot];
            if !guarded_stack.iter().any(|(_, g)| g == rq) {
                return true;
            }
        }
        cursor = dot + 1 + getter.len();
    }
    false
}

/// Rewrites unguarded hit-only `<rq>.Committed*()` calls, coalescing consecutive
/// declaration statements on the same `<rq>` into a single `[branch]` block and
/// leaving calls already inside `if (<rq>.CommittedStatus() ...)` untouched.
fn guard_committed_rayquery_hlsl(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 1024);
    out.push_str("#include \"intel_rayquery_guards.hlsli\"\n");
    let mut depth = 0usize;
    let mut guarded_stack: Vec<(usize, String)> = Vec::new();
    let mut pending_rq: Option<String> = None;
    let mut batch: Vec<DeclCall> = Vec::new();
    for line in source.split('\n') {
        let (code, comment) = match line.find("//") {
            Some(at) => (&line[..at], &line[at..]),
            None => (line, ""),
        };
        let matched_rq = match_hit_guard_if(code).map(str::to_owned);
        let has_braces = code.contains('{') || code.contains('}');
        if !has_braces
            && matched_rq.is_none()
            && has_unguarded_in_code(code, &guarded_stack)
            && let Some(decl) = parse_simple_committed_decl(code, comment)
        {
            if batch.last().is_some_and(|prev| prev.rq != decl.rq || prev.indent != decl.indent) {
                flush_coalesced_decls(&mut out, &mut batch);
            }
            batch.push(decl);
            continue;
        }
        flush_coalesced_decls(&mut out, &mut batch);
        if let Some(ref rq) = matched_rq
            && !code.contains('{')
        {
            pending_rq = Some(rq.clone());
        }
        let mut take_here = matched_rq.clone();
        for ch in code.chars() {
            if ch == '{' {
                depth += 1;
                if let Some(rq) = take_here.take().or_else(|| pending_rq.take()) {
                    guarded_stack.push((depth, rq));
                }
            } else if ch == '}' {
                while guarded_stack.last().is_some_and(|(d, _)| *d == depth) {
                    guarded_stack.pop();
                }
                depth = depth.saturating_sub(1);
            }
        }
        if !code.contains('{') && matched_rq.is_none() && !code.trim().is_empty() {
            pending_rq = None;
        }
        if matched_rq.is_some() && !code.trim_start().starts_with("[branch]") {
            let indent_len = code.len() - code.trim_start().len();
            out.push_str(&code[..indent_len]);
            out.push_str("[branch] ");
            out.push_str(&code[indent_len..]);
        } else {
            out.push_str(&rewrite_committed_getters_in_code(code, &guarded_stack));
        }
        out.push_str(comment);
        out.push('\n');
    }
    flush_coalesced_decls(&mut out, &mut batch);
    if out.ends_with('\n') && !source.ends_with('\n') {
        out.pop();
    }
    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn rewrite_committed_getters_in_code(code: &str, guarded_stack: &[(usize, String)]) -> String {
    if !has_unguarded_in_code(code, guarded_stack) {
        return code.to_owned();
    }
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len() + 64);
    let mut cursor = 0usize;
    while let Some(rel_dot) = code[cursor..].find(".Committed") {
        let dot = cursor + rel_dot;
        let after_dot = &code[dot + 1..];
        let matched = HIT_ONLY_COMMITTED_GETTERS.iter().copied().find(|getter| {
            after_dot
                .strip_prefix(getter)
                .is_some_and(|rest| rest.trim_start().starts_with("()"))
        });
        let Some(getter) = matched else {
            out.push_str(&code[cursor..dot + 10]);
            cursor = dot + 10;
            continue;
        };
        let mut ident_start = dot;
        while ident_start > cursor && is_ident_byte(bytes[ident_start - 1]) {
            ident_start -= 1;
        }
        let rq = &code[ident_start..dot];
        if ident_start == dot
            || bytes[ident_start].is_ascii_digit()
            || guarded_stack.iter().any(|(_, g)| g == rq)
        {
            out.push_str(&code[cursor..dot + 1 + getter.len()]);
            cursor = dot + 1 + getter.len();
            continue;
        }
        let after_getter = &after_dot[getter.len()..];
        let parens_offset = after_getter.find("()").expect("checked starts_with ()");
        let call_end = dot + 1 + getter.len() + parens_offset + 2;
        out.push_str(&code[cursor..ident_start]);
        out.push_str("larp_rq_");
        out.push_str(getter);
        out.push('(');
        out.push_str(rq);
        out.push(')');
        cursor = call_end;
    }
    out.push_str(&code[cursor..]);
    out
}

fn contains_ident_subscript(code: &str, var: &str) -> bool {
    let needle = format!("{var}[");
    let bytes = code.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = code[start..].find(&needle) {
        let idx = start + rel;
        if idx == 0 || !is_ident_byte(bytes[idx - 1]) {
            return true;
        }
        start = idx + needle.len();
    }
    false
}

fn is_pure_direct_slm_write(trimmed: &str, var: &str) -> bool {
    let prefix = format!("{var}[");
    if !trimmed.starts_with(&prefix) || !trimmed.ends_with(';') {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let mut bracket_depth = 0usize;
    let mut after_lhs = None;
    for (i, &b) in bytes[var.len()..].iter().enumerate() {
        match b {
            b'[' => bracket_depth += 1,
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                if bracket_depth == 0 {
                    after_lhs = Some(var.len() + i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(pos) = after_lhs else {
        return false;
    };
    let rest = trimmed[pos..].trim_start();
    let Some(rhs) = rest.strip_prefix('=') else {
        return false;
    };
    if rhs.starts_with('=') {
        return false;
    }
    !contains_ident_subscript(rhs, var)
}

/// Inserts deadlock-safe `GroupMemoryBarrier();` (`TGSM_FENCE` without
/// `SYNC_THREAD_GROUP`) around `groupshared` exchanges in barrierless
/// `[WaveSize(32)]` replacement compute shaders (`CS_TraceShadowRays_*`,
/// `Primary_GatherVBuffer*`, `IrradianceCache_*`), preventing dual-SIMD16 SLM
/// store/load races on Intel Xe2 without affecting non-Intel containers.
fn fence_barrierless_wave32_groupshared_hlsl(source: &str) -> String {
    if !source.contains("[WaveSize(32)]")
        || !source.contains("groupshared ")
        || source.contains("GroupMemoryBarrier")
        || source.contains("AllMemoryBarrier")
    {
        return source.to_owned();
    }
    let mut vars: Vec<String> = Vec::new();
    for line in source.lines() {
        let code = line.split("//").next().unwrap_or(line).trim();
        if let Some(rest) = code.strip_prefix("groupshared ")
            && rest.ends_with(';')
            && let Some(bracket) = rest.find('[')
        {
            let before = rest[..bracket].trim_end();
            if let Some(var) = before.split_whitespace().last()
                && !var.is_empty()
                && var.bytes().all(is_ident_byte)
            {
                vars.push(var.to_owned());
            }
        }
    }
    vars.retain(|var| {
        source.lines().any(|line| {
            let code = line.split("//").next().unwrap_or(line).trim();
            !code.starts_with("groupshared ")
                && contains_ident_subscript(code, var)
                && !is_pure_direct_slm_write(code, var)
        })
    });
    if vars.is_empty() {
        return source.to_owned();
    }
    let mut out = String::with_capacity(source.len() + 1024);
    let mut depth = 0usize;
    let mut prev_stmt_boundary = true;
    let mut last_was_barrier = false;
    for (idx, raw_line) in source.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line_no_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let code = line_no_cr.split("//").next().unwrap_or(line_no_cr);
        let trimmed = code.trim();
        let accesses_slm = depth > 0
            && !trimmed.is_empty()
            && !trimmed.starts_with("groupshared ")
            && vars.iter().any(|v| contains_ident_subscript(trimmed, v));
        let indent_len = line_no_cr.len() - line_no_cr.trim_start().len();
        let indent = &line_no_cr[..indent_len];
        if accesses_slm && prev_stmt_boundary && !last_was_barrier {
            out.push_str(indent);
            out.push_str("GroupMemoryBarrier();\n");
        }
        out.push_str(line_no_cr);
        last_was_barrier = false;
        let mutates_slm = accesses_slm
            && trimmed.ends_with(';')
            && (trimmed.starts_with("Interlocked")
                || vars.iter().any(|v| trimmed.starts_with(&format!("{v}["))));
        if mutates_slm {
            out.push('\n');
            out.push_str(indent);
            out.push_str("GroupMemoryBarrier();");
            last_was_barrier = true;
        }
        for b in trimmed.bytes() {
            match b {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if !trimmed.is_empty() {
            prev_stmt_boundary = trimmed.ends_with(';')
                || trimmed.ends_with('{')
                || trimmed.ends_with('}');
        }
    }
    out
}

fn write_if_changed(path: &Path, content: &str) {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{}: {e}", parent.display()));
    }
    std::fs::write(path, content).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

fn replacements() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let shaders = repo.join("shaders");
    let sources = shaders.join("replace");
    let out = repo.join("target").join("shader-replace");
    let intel_src = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("intel-rt-src");
    println!("cargo:rerun-if-changed={}", shaders.display());
    println!("cargo:rerun-if-changed={}", out.display());
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rerun-if-env-changed=LARP_DXC_JOBS");
    // The compiler is an input too: a newer dxc can emit different DXIL, and
    // an output kept from the old one would never be rebuilt. The compiler's
    // file is watched (`dxc` finds the one a bare name has on the path, and
    // watches `PATH` then); `DXC` itself is watched above. One that is no
    // file cannot be watched: say so, since its outputs are not rebuilt when
    // it is replaced.
    let compiler = dxc();
    if compiler.is_file() {
        println!("cargo:rerun-if-changed={}", compiler.display());
    } else {
        println!(
            "cargo:warning=dxc ({}) is not a file found by DXC, the Windows Kits or PATH: the compiler is not \
             cache-tracked, so replacing it does not rebuild target/shader-replace; name its file in DXC",
            compiler.display()
        );
    }
    let mut files = source_files(&sources).unwrap_or_else(|e| {
        panic!(
            "{e}; include `shaders/replace` (also in sparse checkouts); refusing incomplete build"
        )
    });
    // `source_files` lists one directory: a subdirectory under it would be
    // skipped without a word, so refuse it instead of building a smaller set.
    for path in &files {
        if path.is_dir() {
            panic!(
                "{}: subdirectories under shaders/replace are not compiled; move its files up",
                path.display()
            );
        }
    }
    files.sort();
    std::fs::create_dir_all(&out).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    std::fs::create_dir_all(&intel_src).unwrap_or_else(|e| panic!("{}: {e}", intel_src.display()));
    write_if_changed(&intel_src.join("intel_rayquery_guards.hlsli"), INTEL_RAYQUERY_GUARDS_HEADER);
    for header in ["view_heap_layout.hlsli", "trace_shadow_rays.hlsli"] {
        let hdr_path = sources.join(header);
        if hdr_path.is_file() {
            let hdr_text = std::fs::read_to_string(&hdr_path)
                .unwrap_or_else(|e| panic!("{}: {e}", hdr_path.display()));
            let transformed = if header == "trace_shadow_rays.hlsli" {
                guard_committed_rayquery_hlsl(&hdr_text)
            } else {
                hdr_text
            };
            write_if_changed(&intel_src.join(header), &transformed);
        }
    }
    let mut include = None;
    shader_inputs(&shaders, &mut include);
    // The compiler is an input like an include: an output older than the
    // compiler is rebuilt, so a dxc update does not keep stale DXIL.
    if compiler.is_file() {
        include = include.max(modified(&compiler));
    }
    let mut failed: Vec<String> = Vec::new();
    let mut jobs: Vec<(PathBuf, PathBuf, &'static str, Option<u32>, &'static str)> = Vec::new();
    for path in &files {
        let (Some(name), Some(kind)) =
            (path.file_stem().and_then(|s| s.to_str()), path.extension().and_then(|e| e.to_str()))
        else {
            continue;
        };
        if !matches!(kind, "hlsl" | "views" | "interface") {
            continue;
        }
        let Some(profile) = profile(name) else {
            failed.push(format!("{}: not named <16 hex digits>.<compute|pixel|vertex|mesh>.{kind}", path.display()));
            continue;
        };
        let from = modified(path);
        if kind != "hlsl" {
            // A `.views`/`.interface` is data for the `.hlsl` of the same
            // name (the stem): one without it would be copied for nothing.
            let source = sources.join(format!("{name}.hlsl"));
            if !source.is_file() {
                failed.push(format!(
                    "{}: no source named {}",
                    path.display(),
                    source.display()
                ));
                continue;
            }
            let to = out.join(format!("{name}.{kind}"));
            if modified(&to) < from
                && let Err(e) = std::fs::copy(path, &to)
            {
                failed.push(format!("{}: {e}", to.display()));
            }
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let uses_layout = source.lines().any(|line| {
            line.trim_start().starts_with("#include")
                && (line.contains("view_heap_layout.hlsli") || line.contains("trace_shadow_rays.hlsli"))
        });
        let needs_nvidia_od = name == "191ecaed66eea3b1.compute";
        let fenced_source = fence_barrierless_wave32_groupshared_hlsl(&source);
        let has_slm_fence = fenced_source != source;
        let has_rayquery = source.contains("RayQuery<") || source.contains("trace_shadow_rays.hlsli");
        let needs_intel_rt = has_rayquery || has_slm_fence;
        let intel_path = needs_intel_rt.then(|| {
            let dst = intel_src.join(format!("{name}.hlsl"));
            let transformed = if has_rayquery {
                guard_committed_rayquery_hlsl(&fenced_source)
            } else {
                fenced_source
            };
            write_if_changed(&dst, &transformed);
            dst
        });
        if !needs_intel_rt {
            let _ = std::fs::remove_file(out.join("intel-rt").join(format!("{name}.dxil")));
            let _ = std::fs::remove_file(out.join("intel-rt").join("heap-2097152").join(format!("{name}.dxil")));
        }
        let mut variants: Vec<(PathBuf, PathBuf, Option<u32>, &str)> = [
            (path.clone(), out.clone(), uses_layout.then_some(1_000_000), "-O3"),
        ]
        .into_iter()
        .chain(uses_layout.then(|| (path.clone(), out.join("heap-2097152"), Some(2_097_152), "-O3")))
        .chain(needs_nvidia_od.then(|| (path.clone(), out.join("nvidia-od"), uses_layout.then_some(1_000_000), "-Od")))
        .chain((needs_nvidia_od && uses_layout).then(|| {
            (path.clone(), out.join("nvidia-od").join("heap-2097152"), Some(2_097_152), "-Od")
        }))
        .collect();
        if let Some(ip) = intel_path {
            let intel_from = modified(&ip);
            let dir_1m = out.join("intel-rt");
            std::fs::create_dir_all(&dir_1m).unwrap_or_else(|e| panic!("{}: {e}", dir_1m.display()));
            let to_1m = dir_1m.join(format!("{name}.dxil"));
            if !modified(&to_1m).is_some_and(|made| Some(made) >= intel_from && Some(made) >= include) {
                jobs.push((ip.clone(), to_1m, profile, uses_layout.then_some(1_000_000), "-O3"));
            }
            if uses_layout {
                let dir_2m = dir_1m.join("heap-2097152");
                std::fs::create_dir_all(&dir_2m).unwrap_or_else(|e| panic!("{}: {e}", dir_2m.display()));
                let to_2m = dir_2m.join(format!("{name}.dxil"));
                if !modified(&to_2m).is_some_and(|made| Some(made) >= intel_from && Some(made) >= include) {
                    jobs.push((ip, to_2m, profile, Some(2_097_152), "-O3"));
                }
            }
        }
        for (src_path, dir, heap_size, opt_flag) in variants.drain(..) {
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let to = dir.join(format!("{name}.dxil"));
            if modified(&to).is_some_and(|made| Some(made) >= from && Some(made) >= include) {
                continue;
            }
            jobs.push((src_path, to, profile, heap_size, opt_flag));
        }
    }
    if !jobs.is_empty() {
        // Every job runs in the pool (see `parallel_jobs`), largest first, so
        // the longest compiles never start last and run alone.
        jobs.sort_by_cached_key(|(from, ..)| std::cmp::Reverse(std::fs::metadata(from).map_or(0, |m| m.len())));
        let workers = parallel_jobs().min(jobs.len());
        let next = AtomicUsize::new(0);
        let compile_failed = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some((from, to, profile, heap_size, opt_flag)) = jobs.get(index) else {
                            break;
                        };
                        if let Err(e) = compile(&compiler, from, to, profile, *heap_size, opt_flag) {
                            compile_failed.lock().unwrap().push((index, e));
                        }
                    }
                });
            }
        });
        let mut compile_failed = compile_failed.into_inner().unwrap();
        compile_failed.sort_by_key(|(index, _)| *index);
        failed.extend(compile_failed.into_iter().map(|(_, e)| e));
    }
    assert!(failed.is_empty(), "replacement shaders:\n{}", failed.join("\n"));
}
