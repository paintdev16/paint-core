//! Embedded QuickJS solver for YouTube's `sig` and `n` URL challenges using
//! `yt-dlp/ejs 0.9.0` (Unlicense / ISC / MIT).
//!
//! Preprocessed player scripts and compiled QuickJS bytecode are cached on disk
//! so subsequent solves start quickly, and the worker thread exits after 20 s idle
//! to release QuickJS memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use reqwest::{Client, Url};
use rquickjs::{Context, Runtime, qjs};
use serde_json::Value;
use tokio::sync::oneshot;

const EJS_LIB: &str = include_str!("../assets/ejs/yt.solver.lib.min.js");
const EJS_CORE: &str = include_str!("../assets/ejs/yt.solver.core.js");
const SHIM: &str = "globalThis.structuredClone ??= (x) => JSON.parse(JSON.stringify(x));";
const EJS_VERSION: &str = "0.9.0";
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const PLAYER_TTL: Duration = Duration::from_secs(3600);
const FAIL_COOLDOWN: Duration = Duration::from_secs(600);
const JS_LIMIT: Duration = Duration::from_secs(60);
const KEPT_VERSIONS: usize = 2;

static CACHE_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);
static GLOBAL_SOLVER: Mutex<Option<Arc<Solver>>> = Mutex::new(None);

/// Configures the directory where preprocessed YouTube player scripts and bytecode
/// are cached. Call once at startup (e.g., Android app `filesDir` or `cacheDir`).
pub fn configure_cache_dir(path: impl Into<PathBuf>) {
    let dir = path.into();
    *CACHE_DIR.write().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
    *GLOBAL_SOLVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Solver::new(&dir)));
}

pub(crate) fn global_solver() -> Arc<Solver> {
    let mut guard = GLOBAL_SOLVER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(solver) = guard.as_ref() {
        return Arc::clone(solver);
    }
    let dir = CACHE_DIR
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("paint-core-ejs"));
    let solver = Arc::new(Solver::new(&dir));
    *guard = Some(Arc::clone(&solver));
    solver
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Script {
    Web,
    Tv,
}

impl Script {
    fn path(self) -> &'static str {
        match self {
            Self::Web => "player_ias.vflset/en_US/base.js",
            Self::Tv => "player_ias_tcl.vflset/en_US/base.js",
        }
    }

    fn stem(self, id: &str) -> String {
        match self {
            Self::Web => id.to_owned(),
            Self::Tv => format!("{id}-tv"),
        }
    }

    fn of_stem(stem: &str) -> Self {
        if stem.ends_with("-tv") {
            Self::Tv
        } else {
            Self::Web
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlayerInfo {
    pub id: String,
    pub sts: u32,
    pub script: Script,
}

struct SolveJob {
    path: PathBuf,
    n: Option<String>,
    sig: Option<String>,
    reply: oneshot::Sender<Result<(Option<String>, Option<String>), String>>,
}

#[derive(Default)]
struct ScriptSlot {
    preparing: tokio::sync::Mutex<()>,
    player: Mutex<Option<(PlayerInfo, Instant)>>,
    failed_at: Mutex<Option<Instant>>,
}

impl ScriptSlot {
    fn fresh(&self) -> Option<PlayerInfo> {
        self.player
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(_, at)| at.elapsed() < PLAYER_TTL)
            .map(|(p, _)| p.clone())
    }
}

pub(crate) struct Solver {
    dir: PathBuf,
    worker: Mutex<Option<Sender<SolveJob>>>,
    web: ScriptSlot,
    tv: ScriptSlot,
    sts_only: Mutex<Option<(u32, Instant)>>,
    prepare_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Solver {
    fn new(data_dir: &Path) -> Self {
        let root = data_dir.join("ejs");
        remove_other_versions(&root);
        let dir = root.join(EJS_VERSION);
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            worker: Mutex::new(None),
            web: ScriptSlot::default(),
            tv: ScriptSlot::default(),
            sts_only: Mutex::new(None),
            prepare_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn slot(&self, script: Script) -> &ScriptSlot {
        match script {
            Script::Web => &self.web,
            Script::Tv => &self.tv,
        }
    }

    /// Returns the active web player's `signatureTimestamp` without waiting for `preprocess_player`.
    pub(crate) async fn web_sts(&self, client: &Client) -> Result<u32, String> {
        if let Some(info) = self.web.fresh() {
            return Ok(info.sts);
        }
        if let Some((sts, at)) = *self.sts_only.lock().unwrap_or_else(|e| e.into_inner())
            && at.elapsed() < PLAYER_TTL
        {
            return Ok(sts);
        }
        let iframe = fetch_text(client, "https://www.youtube.com/iframe_api").await?;
        let id = player_id(&iframe)
            .ok_or_else(|| "no se encontró versión de player en iframe_api".to_owned())?;
        let stem = Script::Web.stem(&id);
        let js_path = self.dir.join(format!("{stem}.js"));
        let sts_path = self.dir.join(format!("{stem}.sts"));
        let sts = match read_kept_sts(&js_path, &sts_path) {
            Some(sts) => sts,
            None => {
                let url = format!(
                    "https://www.youtube.com/s/player/{id}/{}",
                    Script::Web.path()
                );
                let base_js = fetch_text(client, &url).await?;
                signature_timestamp(&base_js)
                    .ok_or_else(|| format!("sin signatureTimestamp en player {stem}"))?
            }
        };
        *self.sts_only.lock().unwrap_or_else(|e| e.into_inner()) = Some((sts, Instant::now()));
        Ok(sts)
    }

    pub(crate) async fn player(
        &self,
        client: &Client,
        script: Script,
    ) -> Result<PlayerInfo, String> {
        let slot = self.slot(script);
        let _guard = slot.preparing.lock().await;
        if let Some(info) = slot.fresh() {
            return Ok(info);
        }
        if slot
            .failed_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < FAIL_COOLDOWN)
        {
            return Err("el script del reproductor falló hace poco".into());
        }
        let result = self.prepare(client, script).await;
        match &result {
            Ok(info) => {
                *slot.player.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((info.clone(), Instant::now()));
            }
            Err(_) => {
                *slot.failed_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
        }
        result
    }

    async fn prepare(&self, client: &Client, script: Script) -> Result<PlayerInfo, String> {
        let iframe = fetch_text(client, "https://www.youtube.com/iframe_api").await?;
        let id = player_id(&iframe)
            .ok_or_else(|| "no se encontró versión de player en iframe_api".to_owned())?;
        let stem = script.stem(&id);
        let js_path = self.dir.join(format!("{stem}.js"));
        let sts_path = self.dir.join(format!("{stem}.sts"));
        let sts = match read_kept_sts(&js_path, &sts_path) {
            Some(sts) => {
                if let Ok(f) = std::fs::File::options().write(true).open(&sts_path) {
                    let _ = f.set_modified(SystemTime::now());
                }
                sts
            }
            None => {
                let url = format!("https://www.youtube.com/s/player/{id}/{}", script.path());
                let base_js = fetch_text(client, &url).await?;
                let sts = signature_timestamp(&base_js)
                    .ok_or_else(|| format!("sin signatureTimestamp en player {stem}"))?;
                let _turn = self.prepare_lock.lock().await;
                let (tx, rx) = oneshot::channel();
                let stop = Arc::new(AtomicBool::new(false));
                let stop_clone = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("paint-jsc-prep".into())
                    .spawn(move || {
                        let res = preprocess_player(&base_js, &stop_clone);
                        let _ = tx.send(res);
                    })
                    .map_err(|e| e.to_string())?;
                let pre = rx.await.map_err(|e| e.to_string())??;
                let _ = std::fs::create_dir_all(&self.dir);
                write_atomic(&js_path, pre.as_bytes()).map_err(|e| e.to_string())?;
                write_atomic(&sts_path, sts.to_string().as_bytes()).map_err(|e| e.to_string())?;
                prune_old_players(&self.dir, script);
                crate::android_diag(&format!("jsc prepared player {stem} sts={sts}"));
                sts
            }
        };
        Ok(PlayerInfo { id, sts, script })
    }

    pub(crate) async fn solve(
        &self,
        player: &PlayerInfo,
        n: Option<String>,
        sig: Option<String>,
    ) -> Result<(Option<String>, Option<String>), String> {
        if n.is_none() && sig.is_none() {
            return Ok((None, None));
        }
        let path = self
            .dir
            .join(format!("{}.js", player.script.stem(&player.id)));
        let (reply, rx) = oneshot::channel();
        self.dispatch(SolveJob {
            path: path.clone(),
            n: n.clone(),
            sig: sig.clone(),
            reply,
        })?;
        match rx.await {
            Ok(res) => res,
            Err(_) => {
                // Worker exited on idle timeout right as the job was sent; retry once.
                let (reply, rx) = oneshot::channel();
                self.dispatch(SolveJob {
                    path,
                    n,
                    sig,
                    reply,
                })?;
                rx.await.map_err(|e| e.to_string())?
            }
        }
    }

    fn dispatch(&self, mut job: SolveJob) -> Result<(), String> {
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            match tx.send(job) {
                Ok(()) => return Ok(()),
                Err(err) => job = err.0,
            }
        }
        let (tx, rx) = mpsc::channel::<SolveJob>();
        std::thread::Builder::new()
            .name("paint-jsc".into())
            .spawn(move || {
                let mut loaded: Option<(PathBuf, Runtime, Context)> = None;
                loop {
                    match rx.recv_timeout(IDLE_TIMEOUT) {
                        Ok(job) => {
                            if loaded.as_ref().is_none_or(|(p, ..)| *p != job.path) {
                                loaded = None;
                                match load_solver_runtime(&job.path) {
                                    Ok((rt, ctx)) => loaded = Some((job.path.clone(), rt, ctx)),
                                    Err(err) => {
                                        let _ = job.reply.send(Err(err));
                                        continue;
                                    }
                                }
                            }
                            let (_, rt, ctx) = loaded.as_ref().expect("loaded runtime");
                            set_watchdog(rt);
                            let _ = job.reply.send(eval_solve(ctx, job.n, job.sig));
                        }
                        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        tx.send(job)
            .map_err(|_| "no se pudo iniciar el hilo de QuickJS".to_owned())?;
        *guard = Some(tx);
        Ok(())
    }
}

/// Resolves a format's URL, solving `signatureCipher` and/or `n` throttling parameters.
pub(crate) async fn resolve_format_url(
    solver: &Solver,
    player: &PlayerInfo,
    format: &Value,
) -> Result<Url, String> {
    let (raw, cipher) = match format["url"].as_str() {
        Some(u) => (u.to_owned(), None),
        None => {
            let cipher_str = format["signatureCipher"]
                .as_str()
                .ok_or_else(|| "el formato no contiene url ni signatureCipher".to_owned())?;
            parse_signature_cipher(cipher_str)?
        }
    };
    let mut url = Url::parse(&raw).map_err(|e| format!("URL de formato inválida: {e}"))?;
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let n = pairs.iter().find(|(k, _)| k == "n").map(|(_, v)| v.clone());
    let sig_in = cipher.as_ref().map(|(s, _)| s.clone());
    let (n_out, sig_out) = solver.solve(player, n, sig_in).await?;
    if let Some(new_n) = n_out {
        for (k, v) in &mut pairs {
            if k == "n" {
                *v = new_n.clone();
            }
        }
    }
    if let (Some(sig), Some((_, sp))) = (sig_out, cipher) {
        pairs.retain(|(k, _)| k != &sp);
        pairs.push((sp, sig));
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(url)
}

fn parse_signature_cipher(cipher: &str) -> Result<(String, Option<(String, String)>), String> {
    let parsed = Url::parse(&format!("http://placeholder/?{cipher}"))
        .map_err(|e| format!("signatureCipher inválido: {e}"))?;
    let get = |name: &str| {
        parsed
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let url = get("url").ok_or_else(|| "signatureCipher sin url".to_owned())?;
    let s = get("s").ok_or_else(|| "signatureCipher sin s".to_owned())?;
    let sp = get("sp").unwrap_or_else(|| "signature".into());
    Ok((url, Some((s, sp))))
}

async fn fetch_text(client: &Client, url: &str) -> Result<String, String> {
    let resp = tokio::time::timeout(Duration::from_secs(15), client.get(url).send())
        .await
        .map_err(|_| "timeout descargando script de reproductor".to_owned())?
        .map_err(|e| e.without_url().to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} descargando script", resp.status()));
    }
    let bytes = tokio::time::timeout(Duration::from_secs(20), resp.bytes())
        .await
        .map_err(|_| "timeout leyendo script de reproductor".to_owned())?
        .map_err(|e| e.without_url().to_string())?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err("script del reproductor demasiado grande".into());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| "script del reproductor no UTF-8".into())
}

fn remove_other_versions(root: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if entry.file_name() != EJS_VERSION {
            let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                std::fs::remove_dir_all(entry.path())
            } else {
                std::fs::remove_file(entry.path())
            };
        }
    }
}

fn read_kept_sts(js: &Path, sts: &Path) -> Option<u32> {
    if !js.exists() {
        return None;
    }
    std::fs::read_to_string(sts).ok()?.trim().parse().ok()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn prune_old_players(dir: &Path, script: Script) {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_none_or(|e| e != "tmp"))
        .collect();
    let stem_of = |p: &Path| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| Script::of_stem(s) == script)
            .map(str::to_owned)
    };
    let mut players: Vec<(SystemTime, String)> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "sts"))
        .filter_map(|p| {
            let mtime = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
            Some((mtime, stem_of(p)?))
        })
        .collect();
    players.sort_by(|a, b| b.cmp(a));
    players.truncate(KEPT_VERSIONS);
    for file in &files {
        if stem_of(file).is_some_and(|s| players.iter().all(|(_, k)| *k != s)) {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn js_error(ctx: &rquickjs::Ctx, err: rquickjs::Error) -> String {
    if matches!(err, rquickjs::Error::Exception) {
        let ex = ctx.catch();
        let msg = ex
            .as_exception()
            .map(|x| x.to_string())
            .or_else(|| ex.as_string().and_then(|s| s.to_string().ok()));
        format!("js: {}", msg.unwrap_or_else(|| "exception".into()))
    } else {
        format!("js: {err}")
    }
}

fn set_watchdog(rt: &Runtime) {
    let deadline = Instant::now() + JS_LIMIT;
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
}

fn preprocess_player(base: &str, stop: &Arc<AtomicBool>) -> Result<String, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(64 << 20);
    let deadline = Instant::now() + JS_LIMIT;
    let stop_flag = Arc::clone(stop);
    rt.set_interrupt_handler(Some(Box::new(move || {
        Instant::now() >= deadline || stop_flag.load(Ordering::Relaxed)
    })));
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    ctx.with(|ctx| {
        let input = serde_json::json!({
            "type": "player",
            "player": base,
            "output_preprocessed": true,
            "requests": []
        });
        let src = format!(
            "{SHIM}\n{EJS_LIB}\nfunction require(name) {{ return lib.lib[name]; }}\n{EJS_CORE}\nJSON.stringify(jsc.default({input}))"
        );
        let out: String = ctx.eval(src).map_err(|e| js_error(&ctx, e))?;
        let val: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
        val["preprocessed_player"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "el solver EJS no devolvió preprocessed_player".to_owned())
    })
}

fn load_solver_runtime(path: &Path) -> Result<(Runtime, Context), String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(64 << 20);
    set_watchdog(&rt);
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    let qbc = path.with_extension("qbc");
    let loaded_from_cache = std::fs::read(&qbc)
        .ok()
        .is_some_and(|bc| ctx.with(|ctx| eval_bytecode(&ctx, &bc)).is_ok());
    if !loaded_from_cache {
        let script = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let bc = compile_solver(&script)?;
        ctx.with(|ctx| eval_bytecode(&ctx, &bc))?;
        let _ = write_atomic(&qbc, &bc);
    }
    Ok((rt, ctx))
}

fn compile_solver(pre: &str) -> Result<Vec<u8>, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_max_stack_size(64 << 20);
    set_watchdog(&rt);
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    let src =
        format!("var _r = {{n: null, sig: null}};\n(function (_result) {{\n{pre}\n}})(_r);\n\0");
    ctx.with(|ctx| unsafe {
        let c = ctx.as_raw().as_ptr();
        let flags = (qjs::JS_EVAL_TYPE_GLOBAL | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as i32;
        let func = qjs::JS_Eval(
            c,
            src.as_ptr().cast(),
            (src.len() - 1) as _,
            c"solver.js".as_ptr(),
            flags,
        );
        if qjs::JS_IsException(func) {
            return Err(js_error(&ctx, rquickjs::Error::Exception));
        }
        let mut len = 0;
        let write_flags = (qjs::JS_WRITE_OBJ_BYTECODE
            | qjs::JS_WRITE_OBJ_STRIP_SOURCE
            | qjs::JS_WRITE_OBJ_STRIP_DEBUG) as i32;
        let buf = qjs::JS_WriteObject(c, &mut len, func, write_flags);
        qjs::JS_FreeValue(c, func);
        if buf.is_null() {
            return Err("js: no se pudo serializar bytecode".into());
        }
        let out = std::slice::from_raw_parts(buf, len as usize).to_vec();
        qjs::js_free(c, buf.cast());
        Ok(out)
    })
}

fn eval_bytecode(ctx: &rquickjs::Ctx, bc: &[u8]) -> Result<(), String> {
    unsafe {
        let c = ctx.as_raw().as_ptr();
        let func = qjs::JS_ReadObject(
            c,
            bc.as_ptr(),
            bc.len() as _,
            qjs::JS_READ_OBJ_BYTECODE as i32,
        );
        if qjs::JS_IsException(func) {
            return Err(js_error(ctx, rquickjs::Error::Exception));
        }
        let res = qjs::JS_EvalFunction(c, func);
        if qjs::JS_IsException(res) {
            return Err(js_error(ctx, rquickjs::Error::Exception));
        }
        qjs::JS_FreeValue(c, res);
    }
    Ok(())
}

fn eval_solve(
    ctx: &Context,
    n: Option<String>,
    sig: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    ctx.with(|ctx| {
        let run = |kind: &str, input: Option<String>| -> Result<Option<String>, String> {
            let Some(value) = input else { return Ok(None) };
            let encoded = serde_json::to_string(&value).map_err(|e| e.to_string())?;
            let expr = format!("_r.{kind}({encoded})");
            let out: String = ctx.eval(expr).map_err(|e| js_error(&ctx, e))?;
            Ok(Some(out))
        };
        Ok((run("n", n)?, run("sig", sig)?))
    })
}

fn player_id(iframe: &str) -> Option<String> {
    iframe.match_indices("player").find_map(|(i, _)| {
        let rest = iframe[i + 6..].trim_start_matches(['\\', '/']);
        let id = rest.get(..8)?;
        (id.bytes().all(|b| b.is_ascii_hexdigit()) && rest[8..].starts_with(['\\', '/']))
            .then(|| id.to_owned())
    })
}

fn signature_timestamp(base: &str) -> Option<u32> {
    ["signatureTimestamp", "sts"].iter().find_map(|key| {
        base.match_indices(key).find_map(|(i, _)| {
            let rest = base[i + key.len()..]
                .trim_start()
                .strip_prefix(':')?
                .trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            (5..=8)
                .contains(&digits.len())
                .then(|| digits.parse().ok())
                .flatten()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_player_id_and_signature_timestamp() {
        assert_eq!(
            player_id(
                r"var a='https:\/\/www.youtube.com\/s\/player\/5203c085\/www-widgetapi.vflset'"
            )
            .as_deref(),
            Some("5203c085")
        );
        assert_eq!(
            signature_timestamp("x={signatureTimestamp:20732}"),
            Some(20732)
        );
        assert_eq!(
            signature_timestamp("sts:12,signatureTimestamp:20802001"),
            Some(20802001)
        );
    }

    #[test]
    fn parses_signature_cipher_components() {
        let (url, sig) = parse_signature_cipher(
            "s=abc%201&sp=sig&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%3Fn%3Dxyz",
        )
        .unwrap();
        assert_eq!(url, "https://rr1.googlevideo.com/videoplayback?n=xyz");
        assert_eq!(sig, Some(("abc 1".to_owned(), "sig".to_owned())));
    }
}
