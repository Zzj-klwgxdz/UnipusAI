use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const HF_OFFICIAL: &str = "https://huggingface.co";
const HF_MIRROR: &str = "https://hf-mirror.com";
const DEFAULT_SLOW_KBPS: f64 = 100.0;
const DEFAULT_SLOW_WINDOW_SECS: u64 = 20;
const SLOW_WARMUP_SECS: u64 = 10;

#[cfg(windows)]
const FFMPEG_VERSION: &str = "9.1";
#[cfg(windows)]
const FFMPEG_ZIP_SHA256: &str = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd";
#[cfg(windows)]
const FFMPEG_ZIP_URLS: &[&str] = &[
    "https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip",
    "https://ghfast.top/https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip",
    "https://ghproxy.net/https://github.com/GyanD/codexffmpeg/releases/download/9.1/ffmpeg-9.1-essentials_build.zip",
];

static FFMPEG_CACHE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static FFMPEG_SCANNED: AtomicBool = AtomicBool::new(false);
/// 用户已确认可下载的模型名；仅该模型允许本次进程懒下载。
static APPROVED_MODEL: Mutex<Option<String>> = Mutex::new(None);

/// Whisper 模型缓存状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelStatus {
    Ready,
    Partial,
    Missing,
}

fn ffmpeg_cache() -> &'static Mutex<Option<PathBuf>> {
    FFMPEG_CACHE.get_or_init(|| Mutex::new(None))
}

/// 返回可用的 FFmpeg 绝对路径；找不到时返回 None。
pub fn ffmpeg_path() -> Option<PathBuf> {
    let mut guard = ffmpeg_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = guard.as_ref() {
        return Some(path.clone());
    }
    if FFMPEG_SCANNED.load(Ordering::Relaxed) {
        return None;
    }
    let found = find_ffmpeg();
    FFMPEG_SCANNED.store(true, Ordering::Relaxed);
    *guard = found.clone();
    found
}

fn remember_ffmpeg(path: PathBuf) {
    let mut guard = ffmpeg_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(path);
    FFMPEG_SCANNED.store(true, Ordering::Relaxed);
}

/// 本次进程是否有已确认可下载的 Whisper 模型。
pub fn model_download_allowed() -> bool {
    approved_model().is_some()
}

fn approved_model() -> Option<String> {
    APPROVED_MODEL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn approve_model_download(model: &str) {
    *APPROVED_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = Some(model.to_string());
}

fn clear_model_download_approval() {
    *APPROVED_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn model_download_allowed_for(model: &str) -> bool {
    approved_model().as_deref() == Some(model)
}

fn ffmpeg_exe_name() -> String {
    format!("ffmpeg{}", std::env::consts::EXE_SUFFIX)
}

/// FFmpeg 用户级安装目录（由平台数据目录推导，不写死盘符）。
pub fn ffmpeg_install_dir() -> PathBuf {
    app_data_dir().join("tools").join("ffmpeg").join("bin")
}

fn app_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(".unipusai")
        })
        .join("UnipusAI")
}

/// 手动安装 FFmpeg 的命令或提示。
pub fn ffmpeg_install_hint() -> String {
    #[cfg(windows)]
    {
        if program_in_path("winget") {
            return "winget install Gyan.FFmpeg".to_string();
        }
        return "https://www.gyan.dev/ffmpeg/builds/".to_string();
    }

    #[cfg(target_os = "macos")]
    {
        if program_in_path("brew") {
            return "brew install ffmpeg".to_string();
        }
        if program_in_path("port") {
            return "sudo port install ffmpeg".to_string();
        }
        return "先安装 Homebrew（https://brew.sh/），再执行 brew install ffmpeg".to_string();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (cmd, line) in [
            (
                "apt-get",
                "sudo apt-get update && sudo apt-get install -y ffmpeg",
            ),
            ("dnf", "sudo dnf install -y ffmpeg"),
            ("pacman", "sudo pacman -S --needed ffmpeg"),
            ("zypper", "sudo zypper install -y ffmpeg"),
            ("apk", "sudo apk add ffmpeg"),
        ] {
            if program_in_path(cmd) {
                return line.to_string();
            }
        }
        return "请用发行版包管理器安装 ffmpeg（apt/dnf/pacman/zypper/apk）".to_string();
    }

    #[allow(unreachable_code)]
    "请从 FFmpeg 官网下载并加入 PATH".to_string()
}

fn program_in_path(cmd: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let name = if cfg!(windows) {
        format!("{cmd}{}", std::env::consts::EXE_SUFFIX)
    } else {
        cmd.to_string()
    };
    std::env::split_paths(&path).any(|dir| dir.join(&name).is_file())
}

fn find_ffmpeg() -> Option<PathBuf> {
    ffmpeg_candidates()
        .into_iter()
        .find(|candidate| candidate.is_file() && validate_ffmpeg(candidate))
}

fn ffmpeg_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let exe_name = ffmpeg_exe_name();

    if let Some(raw) = std::env::var_os("UNIPUSAI_FFMPEG") {
        let path = PathBuf::from(raw);
        if path.is_dir() {
            push_candidate(&mut out, &path.join(&exe_name));
        } else {
            push_candidate(&mut out, &path);
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        push_candidate(&mut out, &dir.join(&exe_name));
        push_candidate(&mut out, &dir.join("bin").join(&exe_name));
        push_candidate(
            &mut out,
            &dir.join("tools").join("ffmpeg").join("bin").join(&exe_name),
        );
    }

    if let Ok(cwd) = std::env::current_dir() {
        push_candidate(
            &mut out,
            &cwd.join("tools").join("ffmpeg").join("bin").join(&exe_name),
        );
    }

    push_candidate(&mut out, &ffmpeg_install_dir().join(&exe_name));

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            push_candidate(&mut out, &dir.join(&exe_name));
        }
    }

    for dir in platform_install_dirs() {
        push_candidate(&mut out, &dir.join(&exe_name));
    }

    out
}

fn push_candidate(out: &mut Vec<PathBuf>, path: &Path) {
    let key = path_key(path);
    if !out.iter().any(|p| path_key(p) == key) {
        out.push(path.to_path_buf());
    }
}

fn path_key(path: &Path) -> String {
    let value = path.to_string_lossy().replace('/', "\\");
    let value = value.trim_end_matches('\\');
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value.to_string()
    }
}

fn validate_ffmpeg(path: &Path) -> bool {
    Command::new(path)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn platform_install_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Some(dir) = dirs::executable_dir() {
        dirs.push(dir);
    }

    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
            dirs.extend(winget_ffmpeg_bin_dirs(
                &local.join("Microsoft").join("WinGet").join("Packages"),
            ));
        }
        if let Some(choco) = std::env::var_os("ChocolateyInstall").map(PathBuf::from) {
            dirs.push(choco.join("bin"));
            let lib = choco.join("lib").join("ffmpeg");
            if let Some(bin) = find_bin_dir(&lib, 4) {
                dirs.push(bin);
            }
            dirs.push(
                choco
                    .join("lib")
                    .join("ffmpeg")
                    .join("tools")
                    .join("ffmpeg")
                    .join("bin"),
            );
        }
        if let Some(scoop) = std::env::var_os("SCOOP").map(PathBuf::from) {
            dirs.push(scoop.join("shims"));
            dirs.push(
                scoop
                    .join("apps")
                    .join("ffmpeg")
                    .join("current")
                    .join("bin"),
            );
        }
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key).map(PathBuf::from) {
                dirs.push(root.join("ffmpeg").join("bin"));
            }
        }
        if let Some(program_data) = std::env::var_os("ProgramData").map(PathBuf::from) {
            dirs.push(program_data.join("chocolatey").join("bin"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        for key in ["HOMEBREW_PREFIX", "MACPORTS_PREFIX"] {
            if let Some(root) = std::env::var_os(key).map(PathBuf::from) {
                dirs.push(root.join("bin"));
            }
        }
    }

    dirs
}

#[cfg(windows)]
fn winget_ffmpeg_bin_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten().take(512) {
        if !entry
            .file_name()
            .to_string_lossy()
            .to_lowercase()
            .contains("ffmpeg")
        {
            continue;
        }
        if let Some(bin) = find_bin_dir(&entry.path(), 4) {
            out.push(bin);
        }
    }
    out
}

#[cfg(windows)]
fn find_bin_dir(root: &Path, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    if root.join(ffmpeg_exe_name()).is_file() {
        return Some(root.to_path_buf());
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(found) = find_bin_dir(&path, depth - 1)
        {
            return Some(found);
        }
    }
    None
}

/// 启动时检查 FFmpeg/Whisper 模型；只在需要时提示或下载。
pub fn startup_check(whisper_enabled: bool, whisper_model: &str) {
    if std::env::var_os("UNIPUSAI_SKIP_ENV_CHECK").is_some() {
        return;
    }
    if let Err(e) = startup_check_inner(whisper_enabled, whisper_model) {
        eprintln!("[环境检查] 检查失败: {e:#}");
    }
}

fn startup_check_inner(whisper_enabled: bool, whisper_model: &str) -> Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    let ffmpeg = ffmpeg_path();
    match ffmpeg.as_ref() {
        Some(path) => println!("[环境检查] FFmpeg: {}", path.display()),
        None => println!("[环境检查] FFmpeg: 未找到"),
    }

    let status = model_status(whisper_model);
    match &status {
        Ok(ModelStatus::Ready) => {
            let dir = model_dir(whisper_model)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "未知".to_string());
            println!("[环境检查] Whisper 模型({whisper_model}): 已就绪 ({dir})");
        }
        Ok(ModelStatus::Partial) => {
            println!("[环境检查] Whisper 模型({whisper_model}): 文件不完整");
        }
        Ok(ModelStatus::Missing) => {
            println!("[环境检查] Whisper 模型({whisper_model}): 未找到");
        }
        Err(e) => {
            println!("[环境检查] Whisper 模型({whisper_model}): 配置无效 ({e:#})");
        }
    }

    if !whisper_enabled {
        println!("[环境检查] 语音转写未启用（whisper_enabled=false），不会下载依赖。");
        if ffmpeg.is_none() {
            println!(
                "[环境检查] 如需启用语音转写，请先安装 FFmpeg：{}",
                ffmpeg_install_hint()
            );
        }
        if !matches!(&status, Ok(ModelStatus::Ready)) {
            println!(
                "[环境检查] Whisper 模型缓存目录: {}",
                model_cache_root().display()
            );
        }
        return Ok(());
    }

    if ffmpeg.is_none() {
        println!("[环境检查] 缺少 FFmpeg，视频/音频无法转为 16k wav，语音转写会失败。");
        if cfg!(windows) {
            if interactive && confirm("是否自动下载并安装 FFmpeg 到用户目录？") {
                match install_ffmpeg_windows() {
                    Ok(path) => {
                        println!("[环境检查] FFmpeg 已安装: {}", path.display());
                    }
                    Err(e) => {
                        eprintln!("[环境检查] FFmpeg 自动安装失败: {e:#}");
                        println!("[环境检查] 请手动安装 FFmpeg：{}", ffmpeg_install_hint());
                    }
                }
            } else {
                println!("[环境检查] 请手动安装 FFmpeg：{}", ffmpeg_install_hint());
            }
        } else {
            println!(
                "[环境检查] 请在命令行执行以下命令安装 FFmpeg：\n  {}",
                ffmpeg_install_hint()
            );
        }
    }

    if !matches!(&status, Ok(ModelStatus::Ready)) {
        if let Err(e) = &status {
            println!("[环境检查] Whisper 模型配置无效，跳过模型下载: {e:#}");
            clear_model_download_approval();
            return Ok(());
        }

        println!("[环境检查] 缺少 Whisper 模型 {whisper_model}，首次转写需要下载模型文件。");
        if interactive && confirm("是否现在下载 Whisper 模型？") {
            approve_model_download(whisper_model);
            match ensure_model_files(whisper_model) {
                Ok(dir) => {
                    println!("[环境检查] Whisper 模型已就绪: {}", dir.display());
                }
                Err(e) => {
                    clear_model_download_approval();
                    eprintln!("[环境检查] Whisper 模型下载失败: {e:#}");
                    print_model_hint();
                }
            }
        } else {
            clear_model_download_approval();
            println!("[环境检查] 本次跳过 Whisper 模型下载。");
            print_model_hint();
        }
    }

    Ok(())
}

fn print_model_hint() {
    println!(
        "[环境检查] 模型缓存目录: {}；可设置 HF_ENDPOINT=https://hf-mirror.com 后重新启动下载。",
        model_cache_root().display()
    );
}

fn confirm(prompt: &str) -> bool {
    print!("[环境检查] {prompt} [Y/n] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(
        line.trim().to_lowercase().as_str(),
        "" | "y" | "yes" | "是" | "好" | "确定"
    )
}

/// Whisper 模型根缓存目录，保持与旧版路径兼容。
pub fn model_cache_root() -> PathBuf {
    std::env::var_os("HF_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME").map(|p| PathBuf::from(p).join("huggingface"))
        })
        .or_else(|| dirs::home_dir().map(|p| p.join(".cache").join("huggingface")))
        .unwrap_or_else(|| PathBuf::from(".whisper_cache"))
}

/// 返回指定 Whisper 模型的缓存目录。
pub fn model_dir(model: &str) -> Result<PathBuf> {
    let repo = whisper_repo(model)?;
    Ok(model_cache_root()
        .join("whisper-candle")
        .join(repo.replace('/', "__")))
}

fn whisper_repo(model: &str) -> Result<String> {
    let which: whisper_core::WhichModel = model
        .parse()
        .with_context(|| format!("未知 whisper 模型: {model}"))?;
    Ok(which.hf_repo().to_string())
}

/// 检查模型文件是否完整。
pub fn model_status(model: &str) -> Result<ModelStatus> {
    let dir = model_dir(model)?;
    Ok(model_status_at(&dir))
}

fn model_status_at(dir: &Path) -> ModelStatus {
    let config = dir.join("config.json");
    let weights = dir.join("model.safetensors");
    if valid_json_file(&config) && file_len(&weights) > 1_000_000 {
        ModelStatus::Ready
    } else if config.exists() || weights.exists() {
        ModelStatus::Partial
    } else {
        ModelStatus::Missing
    }
}

/// 确保模型文件存在；允许下载时会自动补齐缺失文件。
pub fn ensure_model_files(model: &str) -> Result<PathBuf> {
    let dir = model_dir(model)?;
    if model_status_at(&dir) == ModelStatus::Ready {
        return Ok(dir);
    }
    if !model_download_allowed_for(model) {
        bail!(
            "缺少 Whisper 模型 {model}，本次启动未确认下载该模型；请重新启动并确认下载，或手动放置模型文件到 {}",
            dir.display()
        );
    }

    fs::create_dir_all(&dir).with_context(|| format!("创建模型目录失败: {}", dir.display()))?;
    model_fetch(model, "config.json", true)?;
    model_fetch(model, "model.safetensors", true)?;
    let _ = model_fetch(model, "generation_config.json", false)?;

    if model_status_at(&dir) != ModelStatus::Ready {
        bail!("Whisper 模型文件不完整: {}", dir.display());
    }
    Ok(dir)
}

fn model_fetch(model: &str, filename: &str, required: bool) -> Result<Option<PathBuf>> {
    let dir = model_dir(model)?;
    fs::create_dir_all(&dir).ok();
    let dest = dir.join(filename);
    if file_is_good(&dest, filename) {
        return Ok(Some(dest));
    }
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }

    let repo = whisper_repo(model)?;
    let urls: Vec<String> = model_endpoints()
        .into_iter()
        .map(|endpoint| format!("{endpoint}/{repo}/resolve/main/{filename}"))
        .collect();
    let label = format!("Whisper {filename}");
    match download_file_with_fallback(&urls, &dest, None, &label) {
        Ok(()) => {
            if !file_is_good(&dest, filename) {
                bail!("下载的模型文件无效: {}", dest.display());
            }
            Ok(Some(dest))
        }
        Err(e) if required => Err(e).with_context(|| format!("下载 {filename} 失败")),
        Err(e) => {
            log::warn!("可选模型文件 {filename} 下载失败: {e:#}");
            let _ = fs::remove_file(&dest);
            Ok(None)
        }
    }
}

fn model_endpoints() -> Vec<String> {
    model_endpoints_from(std::env::var("HF_ENDPOINT").ok())
}

fn model_endpoints_from(custom: Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(custom) = custom {
        let custom = custom.trim().trim_end_matches('/').to_string();
        if !custom.is_empty() {
            out.push(custom);
        }
    }
    for endpoint in [HF_OFFICIAL, HF_MIRROR] {
        if !out.iter().any(|item| item == endpoint) {
            out.push(endpoint.to_string());
        }
    }
    out
}

fn file_is_good(path: &Path, filename: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    match filename {
        "config.json" | "generation_config.json" => valid_json_file(path),
        "model.safetensors" => file_len(path) > 1_000_000,
        _ => file_len(path) > 0,
    }
}

fn valid_json_file(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    !text.trim().is_empty() && serde_json::from_str::<serde_json::Value>(&text).is_ok()
}

fn file_len(path: &Path) -> u64 {
    path.metadata().map(|m| m.len()).unwrap_or(0)
}

fn download_file_with_fallback(
    urls: &[String],
    dest: &Path,
    sha256_hex: Option<&str>,
    label: &str,
) -> Result<()> {
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("创建下载目录失败: {}", parent.display()))?;
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let part = dest.with_file_name(format!("{file_name}.part"));
    let mut errors = Vec::new();

    for (index, url) in urls.iter().enumerate() {
        let _ = fs::remove_file(&part);
        println!(
            "[环境检查] 下载 {label}（{}/{}）: {url}",
            index + 1,
            urls.len()
        );
        match download_url(url, &part, label) {
            Ok(()) => {
                if let Some(expected) = sha256_hex {
                    let actual = match sha256_file(&part) {
                        Ok(actual) => actual,
                        Err(e) => {
                            let _ = fs::remove_file(&part);
                            errors.push(format!("{url}: 校验失败: {e:#}"));
                            continue;
                        }
                    };
                    if !actual.eq_ignore_ascii_case(expected) {
                        let _ = fs::remove_file(&part);
                        errors.push(format!("{url}: SHA-256 不匹配"));
                        continue;
                    }
                }
                if let Err(e) = replace_file(&part, dest) {
                    let _ = fs::remove_file(&part);
                    return Err(e);
                }
                return Ok(());
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                errors.push(format!("{url}: {e:#}"));
            }
        }
    }

    bail!("{label} 下载失败:\n{}", errors.join("\n"))
}

fn download_url(url: &str, dest: &Path, label: &str) -> Result<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .user_agent("UnipusAI/0.1")
        .build();
    let resp = agent
        .get(url)
        .call()
        .with_context(|| format!("请求失败: {url}"))?;

    let total = resp
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let compressed = resp
        .header("Content-Encoding")
        .map(|value| !value.eq_ignore_ascii_case("identity"))
        .unwrap_or(false);
    let mut reader = resp.into_reader();
    let mut file =
        File::create(dest).with_context(|| format!("创建下载文件失败: {}", dest.display()))?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut total_read = 0u64;
    let start = Instant::now();
    let mut last_report = start;
    let mut window_start = start;
    let mut window_bytes = 0u64;
    let slow_kbps = slow_kbps();
    let slow_window = slow_window_secs();

    loop {
        let n = reader.read(&mut buf).context("读取下载数据失败")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .with_context(|| format!("写入下载文件失败: {}", dest.display()))?;
        total_read += n as u64;
        window_bytes += n as u64;

        let now = Instant::now();
        if now.duration_since(last_report) >= Duration::from_secs(5) {
            let downloaded = total_read as f64 / 1_048_576.0;
            if total > 0 {
                println!(
                    "[环境检查] {label}: {downloaded:.1}/{:.1} MB",
                    total as f64 / 1_048_576.0
                );
            } else {
                println!("[环境检查] {label}: {downloaded:.1} MB");
            }
            last_report = now;
        }

        if now.duration_since(start) >= Duration::from_secs(SLOW_WARMUP_SECS) {
            let elapsed = now.duration_since(window_start);
            if elapsed >= Duration::from_secs(slow_window) {
                let kbps = window_bytes as f64 / elapsed.as_secs_f64() / 1024.0;
                if kbps < slow_kbps {
                    bail!("下载速度过慢（{kbps:.1} KB/s < {slow_kbps:.1} KB/s），切换镜像");
                }
                window_start = now;
                window_bytes = 0;
            }
        }
    }

    file.flush()
        .with_context(|| format!("刷新下载文件失败: {}", dest.display()))?;
    if total_read == 0 {
        bail!("下载内容为空: {url}");
    }
    if !compressed && total > 0 && total_read < total {
        bail!("下载不完整: {total_read}/{total} 字节");
    }
    Ok(())
}

fn slow_kbps() -> f64 {
    std::env::var("UNIPUSAI_DL_SLOW_KBPS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| *value > 0.0)
        .unwrap_or(DEFAULT_SLOW_KBPS)
}

fn slow_window_secs() -> u64 {
    std::env::var("UNIPUSAI_DL_SLOW_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_SLOW_WINDOW_SECS)
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};

    let mut file = File::open(path).with_context(|| format!("打开文件失败: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("读取文件失败: {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn replace_file(src: &Path, dest: &Path) -> Result<()> {
    if !dest.exists() {
        fs::rename(src, dest)
            .with_context(|| format!("重命名失败: {} -> {}", src.display(), dest.display()))?;
        return Ok(());
    }

    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let backup = dest.with_file_name(format!("{file_name}.old"));
    let _ = fs::remove_file(&backup);
    fs::rename(dest, &backup).with_context(|| format!("备份旧文件失败: {}", dest.display()))?;
    match fs::rename(src, dest) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(e) => {
            let _ = fs::rename(&backup, dest);
            Err(e).with_context(|| format!("替换文件失败: {}", dest.display()))
        }
    }
}

#[cfg(windows)]
fn install_ffmpeg_windows() -> Result<PathBuf> {
    if std::env::consts::ARCH == "x86" {
        bail!("不支持 32 位 Windows 自动安装，请手动安装 FFmpeg");
    }

    let dir = ffmpeg_install_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("创建 FFmpeg 安装目录失败: {}", dir.display()))?;
    let zip_path = dir.join("ffmpeg-download.zip");
    let urls: Vec<String> = FFMPEG_ZIP_URLS
        .iter()
        .map(|url| (*url).to_string())
        .collect();
    download_file_with_fallback(
        &urls,
        &zip_path,
        Some(FFMPEG_ZIP_SHA256),
        &format!("FFmpeg {FFMPEG_VERSION}"),
    )?;

    let target = dir.join(ffmpeg_exe_name());
    let temp = dir.join(format!("{}.new", ffmpeg_exe_name()));
    let extract = (|| -> Result<()> {
        let file = File::open(&zip_path)
            .with_context(|| format!("打开 FFmpeg 压缩包失败: {}", zip_path.display()))?;
        let mut archive = zip::ZipArchive::new(file).context("解析 FFmpeg 压缩包失败")?;
        let mut index = None;
        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            let name = entry.name().replace('\\', "/");
            if name == "bin/ffmpeg.exe" || name.ends_with("/bin/ffmpeg.exe") {
                index = Some(i);
                break;
            }
        }
        let index = index.ok_or_else(|| anyhow::anyhow!("压缩包中未找到 ffmpeg.exe"))?;
        let mut entry = archive.by_index(index)?;
        let mut out =
            File::create(&temp).with_context(|| format!("创建临时文件失败: {}", temp.display()))?;
        std::io::copy(&mut entry, &mut out).context("解压 ffmpeg.exe 失败")?;
        out.flush().context("写入 ffmpeg.exe 失败")?;
        Ok(())
    })();
    if let Err(e) = extract {
        let _ = fs::remove_file(&zip_path);
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    let _ = fs::remove_file(&zip_path);
    if let Err(e) = replace_file(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }

    if !validate_ffmpeg(&target) {
        let _ = fs::remove_file(&target);
        bail!("下载的 FFmpeg 无法运行，请手动安装");
    }
    remember_ffmpeg(target.clone());

    match add_to_user_path(&dir) {
        Ok(()) => println!("[环境检查] 已加入用户 PATH: {}", dir.display()),
        Err(e) => eprintln!("[环境检查] 写入用户 PATH 失败: {e:#}"),
    }
    Ok(target)
}

#[cfg(not(windows))]
fn install_ffmpeg_windows() -> Result<PathBuf> {
    bail!("当前平台不支持自动安装 FFmpeg")
}

#[cfg(windows)]
fn add_to_user_path(dir: &Path) -> Result<()> {
    use windows_registry::{CURRENT_USER, Type, Value};

    let key = CURRENT_USER
        .create("Environment")
        .context("打开 HKCU\\Environment 失败")?;
    let old = match key.get_value("Path") {
        Ok(value) => Some(value),
        // ERROR_FILE_NOT_FOUND：用户 PATH 尚不存在，可以安全新建。
        Err(e) if e.code().0 == 0x8007_0002u32 as i32 => None,
        Err(e) => return Err(anyhow::anyhow!("读取用户 PATH 失败: {e}")),
    };
    let (old_text, value_type) = match old {
        Some(value) => {
            let ty = value.ty();
            if !matches!(ty, Type::String | Type::ExpandString) {
                bail!("用户 PATH 的注册表类型异常（{ty:?}），为安全起见未修改");
            }
            let text =
                String::try_from(value).map_err(|e| anyhow::anyhow!("读取用户 PATH 失败: {e}"))?;
            (text, ty)
        }
        None => (String::new(), Type::ExpandString),
    };

    if path_list_contains(&old_text, dir, true) {
        return Ok(());
    }

    let backup = app_data_dir()
        .join("backup")
        .join(format!("path-{}.txt", unix_timestamp()));
    if let Some(parent) = backup.parent() {
        fs::create_dir_all(parent).ok();
    }
    let _ = fs::write(&backup, &old_text);

    let new_text = append_path_value(&old_text, &dir.to_string_lossy(), true);
    let mut value = Value::from(new_text.as_str());
    value.set_ty(value_type);
    key.set_value("Path", &value)
        .context("写入 HKCU\\Environment\\Path 失败")?;
    broadcast_environment_change();
    Ok(())
}

#[cfg(windows)]
fn broadcast_environment_change() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    let message: Vec<u16> = "Environment\0".encode_utf16().collect();
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            message.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(windows)]
fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(windows)]
fn path_list_contains(old: &str, dir: &Path, case_insensitive: bool) -> bool {
    std::env::split_paths(old).any(|path| {
        path_str_eq(
            &path.to_string_lossy(),
            &dir.to_string_lossy(),
            case_insensitive,
        )
    })
}

#[cfg(windows)]
fn append_path_value(old: &str, new: &str, case_insensitive: bool) -> String {
    if path_list_contains(old, Path::new(new), case_insensitive) {
        return old.to_string();
    }
    if old.trim().is_empty() {
        new.to_string()
    } else {
        format!("{};{}", old.trim_end_matches(';'), new)
    }
}

#[cfg(windows)]
fn path_str_eq(left: &str, right: &str, case_insensitive: bool) -> bool {
    let normalize = |value: &str| {
        let value = value.replace('/', "\\");
        let value = value.trim_end_matches('\\').to_string();
        if case_insensitive {
            value.to_lowercase()
        } else {
            value
        }
    };
    normalize(left) == normalize(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn append_path_dedupes_case_insensitively() {
        let old = r"C:\Windows;C:\Tools";
        let new = r"c:\tools\";
        assert_eq!(append_path_value(old, new, true), old);
    }

    #[cfg(windows)]
    #[test]
    fn append_path_adds_without_leading_semicolon() {
        assert_eq!(append_path_value("", r"C:\Tools", true), r"C:\Tools");
        assert_eq!(
            append_path_value(r"C:\Windows;", r"C:\Tools", true),
            r"C:\Windows;C:\Tools"
        );
    }

    #[test]
    fn startup_check_with_whisper_disabled_stays_read_only() {
        assert!(!model_download_allowed());
        startup_check(false, "base");
        assert!(!model_download_allowed());
    }

    #[test]
    fn model_endpoints_keep_custom_first_and_dedupe() {
        let endpoints = model_endpoints_from(Some("https://hf-mirror.com/".to_string()));
        assert_eq!(
            endpoints,
            vec!["https://hf-mirror.com".to_string(), HF_OFFICIAL.to_string()]
        );
    }

    #[test]
    fn model_status_reports_ready_partial_missing() {
        let dir = test_dir("status");
        assert_eq!(model_status_at(&dir), ModelStatus::Missing);

        fs::write(dir.join("config.json"), "{}").unwrap();
        assert_eq!(model_status_at(&dir), ModelStatus::Partial);

        let weights = dir.join("model.safetensors");
        fs::write(&weights, vec![0u8; 1_000_001]).unwrap();
        assert_eq!(model_status_at(&dir), ModelStatus::Ready);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_file_matches_known_value() {
        let dir = test_dir("sha");
        let path = dir.join("value.txt");
        fs::write(&path, "abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_dir(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "unipusai-env-{name}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
