use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 从可执行文件路径解析 sidecar 资源根目录。
/// 布局规则：
/// - macOS 打包：<App>.app/Contents/MacOS/<exe> → 资源在上级 Contents/Resources
/// - Windows 打包（NSIS）与 dev 模式：资源与 exe 同目录
/// - Linux 打包（deb）：exe 在 /usr/bin，资源在 /usr/lib/<productName>/
/// - Linux 打包（AppImage）：exe 在 $APPDIR/usr/bin，资源在 $APPDIR/usr/lib/<productName>/
pub fn resource_dir_for(exe: &Path) -> PathBuf {
    let dir = exe.parent().expect("exe has no parent");

    // macOS 打包：Contents/MacOS/<exe> → Contents/Resources
    #[cfg(target_os = "macos")]
    {
        if dir.file_name().map(|s| s == "MacOS").unwrap_or(false) {
            return dir.parent().unwrap().join("Resources");
        }
    }

    // Linux：先判断 exe 是否在打包位置，再决定走打包探测还是 dev 兜底
    #[cfg(target_os = "linux")]
    {
        // 判断 exe 是否在 AppImage 挂载目录（$APPDIR/usr/bin）
        let in_appdir = std::env::var("APPDIR")
            .ok()
            .map(|appdir| dir.starts_with(Path::new(&appdir).join("usr").join("bin")))
            .unwrap_or(false);
        // 判断 exe 是否在 deb 安装位置（/usr/bin）
        let in_usr_bin = dir == Path::new("/usr/bin");

        if in_appdir {
            if let Ok(appdir) = std::env::var("APPDIR") {
                let lib = Path::new(&appdir).join("usr").join("lib");
                if let Some(p) = find_resource_dir(&lib) {
                    return p;
                }
            }
            // AppImage 探测失败：回退 exe 同目录，不 fall-through 到宿主 /usr/lib
        } else if in_usr_bin {
            if let Some(p) = find_resource_dir(Path::new("/usr/lib")) {
                return p;
            }
            // deb 探测失败：回退 exe 同目录
        }
        // dev 模式（或打包探测失败）：exe 同目录
        return dir.to_path_buf();
    }

    // Windows 打包与 dev 模式：exe 同目录
    dir.to_path_buf()
}

/// 在 lib 目录下寻找包含 sidecar 资源的子目录（<productName>/）。
/// 校验：必须是目录，且包含 node 子目录（有 node 二进制）或 dsh 子目录（有 lib/bin.js）。
/// 找不到返回 None。
///
/// 说明：此函数仅在 Linux 分支被调用，但故意不加 #[cfg(target_os = "linux")]，
/// 以便在 macOS 上也能被单元测试覆盖（它接收 lib 路径参数，天然可测）。
#[allow(dead_code)]
fn find_resource_dir(lib: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(lib).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // 校验资源存在性：node 二进制 或 dsh/lib/bin.js
        let node_name = if cfg!(target_os = "windows") { "node.exe" } else { "node" };
        let has_node = path.join("node").join(node_name).exists();
        let has_dsh = path.join("dsh").join("lib").join("bin.js").exists();
        if has_node || has_dsh {
            return Some(path);
        }
    }
    None
}

/// 当前可执行文件对应的资源目录
pub fn resource_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("failed to get exe path");
    resource_dir_for(&exe)
}

pub fn node_binary() -> PathBuf {
    let base = resource_dir().join("node");
    let name = if cfg!(target_os = "windows") { "node.exe" } else { "node" };
    base.join(name)
}

pub fn dsh_dir() -> PathBuf {
    resource_dir().join("dsh")
}

/// 内置 npm 的 CLI 入口（构建时由 prepare-bundle.sh 打包到 resources/npm/）。
/// 自动更新用它安装新版 dsh；缺失时自动更新降级为内置版本。
pub fn npm_cli() -> PathBuf {
    resource_dir().join("npm").join("bin").join("npm-cli.js")
}

pub fn profile_dir() -> PathBuf {
    resource_dir().join("profile")
}

// ---------------------------------------------------------------------------
// 日志与残留进程清理
//
// 背景：应用被强杀、覆盖安装或崩溃时，Tauri 的 RunEvent::Exit 不会触发，
// sidecar 会变成孤儿进程继续占用端口。下次启动时 find_free_port 选了新端口，
// 但旧进程仍持有旧端口，且新 sidecar 若命中旧端口会 EADDRINUSE 直接退出，
// 表现为「一直停在设置页」。这里用 pid 文件在启动时清理上一次的残留进程，
// 并把 sidecar 的 stdout/stderr 落到日志文件，启动失败时设置页可展示末尾几行。
// ---------------------------------------------------------------------------

/// 应用数据根目录（与 dsh 自动更新的运行时目录同级）。
pub fn data_root() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dsh-desktop")
}

/// 日志目录：macOS 用 ~/Library/Logs/dsh-desktop，其它平台放数据目录下。
pub fn log_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir()
            .unwrap_or_default()
            .join("Library")
            .join("Logs")
            .join("dsh-desktop")
    }
    #[cfg(not(target_os = "macos"))]
    {
        data_root().join("logs")
    }
}

pub fn log_file_path() -> PathBuf {
    log_dir().join("sidecar.log")
}

fn pid_file_path() -> PathBuf {
    data_root().join("sidecar.pid")
}

/// 可读的本地时间戳（日志分段标题用）。避免为了一个时间串引入日期库。
fn now_string() -> String {
    #[cfg(unix)]
    {
        if let Ok(out) = Command::new("date").arg("+%Y-%m-%d %H:%M:%S %z").output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("epoch {secs}")
}

/// sidecar 日志：同时写入文件与内存环形缓冲（设置页展示末尾 N 行）。
#[derive(Clone)]
struct Logger {
    file: Option<Arc<Mutex<File>>>,
    tail: Arc<Mutex<VecDeque<String>>>,
    start: Instant,
}

impl Logger {
    fn new() -> Self {
        Self {
            file: None,
            tail: Arc::new(Mutex::new(VecDeque::with_capacity(400))),
            start: Instant::now(),
        }
    }

    /// 打开日志文件；超过 5MB 先轮转成 sidecar.log.1，避免无限增长。
    fn attach_file(&mut self) {
        let dir = log_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = log_file_path();
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 5 * 1024 * 1024 {
                let rotated = dir.join("sidecar.log.1");
                let _ = std::fs::remove_file(&rotated);
                let _ = std::fs::rename(&path, &rotated);
            }
        }
        if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
            self.file = Some(Arc::new(Mutex::new(f)));
        }
    }

    fn line(&self, raw: &str) {
        // 单行过长（例如 JSON 日志）会撑爆内存缓冲，截断保留前 600 字符。
        let trimmed = if raw.chars().count() > 600 {
            let mut s: String = raw.chars().take(600).collect();
            s.push('…');
            s
        } else {
            raw.to_string()
        };
        let line = format!("[{:7.2}s] {}", self.start.elapsed().as_secs_f64(), trimmed);
        if let Ok(mut t) = self.tail.lock() {
            t.push_back(line.clone());
            while t.len() > 400 {
                t.pop_front();
            }
        }
        if let Some(file) = &self.file {
            if let Ok(mut f) = file.lock() {
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        }
    }

    fn tail(&self, n: usize) -> Vec<String> {
        self.tail
            .lock()
            .map(|t| t.iter().rev().take(n).rev().cloned().collect())
            .unwrap_or_default()
    }
}

/// 读取日志文件末尾 n 行（应用刚启动、内存缓冲还是空的时候用）。
pub fn read_log_tail(n: usize) -> Vec<String> {
    let text = match std::fs::read_to_string(log_file_path()) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if lines.len() > n {
        lines = lines.split_off(lines.len() - n);
    }
    lines
}

/// 追加一行到 sidecar 日志文件。用于启动阶段（更新检查、残留清理）与失败信息，
/// 这些发生在 Logger 实例挂上文件之前，单独写一条，保证日志能完整还原启动过程。
pub fn append_log(line: &str) {
    let dir = log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = log_file_path();
    // 同一事件可能既由清理逻辑记录、又由启动进度事件记录，连续重复行只留一条
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Some(last) = text.lines().last() {
            if last.ends_with(line) {
                return;
            }
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{}] {line}", now_string());
        let _ = f.flush();
    }
}

/// 进程是否存活
fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
    }
}

/// 校验 pid 对应的进程确实是 dsh sidecar（防止 pid 复用误杀无关进程）。
fn process_is_sidecar(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let out = match Command::new("ps").args(["-p", &pid.to_string(), "-o", "command="]).output() {
            Ok(o) => o,
            Err(_) => return false,
        };
        let cmd = String::from_utf8_lossy(&out.stdout).replace('\\', "/");
        cmd.contains("lib/bin.js") && cmd.contains("dsh")
    }
    #[cfg(target_os = "windows")]
    {
        let out = match Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
        {
            Ok(o) => o,
            Err(_) => return false,
        };
        String::from_utf8_lossy(&out.stdout).to_lowercase().contains("node.exe")
    }
}

/// 清理上一次运行残留的 sidecar（pid 文件 + 进程校验 + 进程树 kill）。
/// 返回清理说明（供启动进度显示）；没有残留时返回 None。
/// 必须在选择端口之前调用，否则残留进程可能恰好占着目标端口。
pub fn cleanup_stale_sidecar() -> Option<String> {
    let path = pid_file_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return None,
    };
    let pid: u32 = match text.trim().parse() {
        Ok(p) => p,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    let alive = process_alive(pid);
    // 先删 pid 文件：无论后续 kill 是否成功，都不该让坏记录一再触发清理
    let _ = std::fs::remove_file(&path);
    if !alive || !process_is_sidecar(pid) {
        return None;
    }
    let _ = kill_tree(pid);
    // 等进程真正退出（最多 3 秒），避免端口仍在 TIME_WAIT/被持有
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && process_alive(pid) {
        thread::sleep(Duration::from_millis(100));
    }
    Some({
        let msg = format!("已清理上次残留的 DSH 服务进程（PID {pid}）");
        append_log(&msg);
        msg
    })
}

pub struct SidecarManager {
    child: Option<Child>,
    /// sidecar 日志（文件 + 内存尾部）
    logger: Logger,
    /// 从 dsh stdout 的 URL 行（`dsh web: http://...`）解析出的认证 URL。
    /// dsh >= 0.1.2 的 URL 携带进程级 token（`?token=`），WebView 需导航到它
    /// 才能完成 cookie 交换；0.1.1 的 URL 无 token，同样可用本槽传递。
    auth_url: Arc<Mutex<Option<String>>>,
}

impl SidecarManager {
    pub fn new() -> Self {
        Self {
            child: None,
            logger: Logger::new(),
            auth_url: Arc::new(Mutex::new(None)),
        }
    }

    /// 最近的 sidecar 日志行（设置页展示用）。
    pub fn tail_log(&self, n: usize) -> Vec<String> {
        self.logger.tail(n)
    }

    /// 启动 dsh web sidecar。
    /// `dsh_root` 为本次使用的 dsh 运行时目录（含 lib/bin.js 与 node_modules）；
    /// 传 None 时用内置目录。data_dir 为 None 时不注入 DSH_HOME（用默认 ~/.dsh）。
    pub fn start(
        &mut self,
        workspace: &str,
        data_dir: Option<&str>,
        port: u16,
        dsh_root: Option<&Path>,
    ) -> Result<(), String> {
        if self.child.is_some() {
            return Err("DSH 服务已在运行中，请先停止再启动".to_string());
        }
        let node = node_binary();
        let dsh_root = dsh_root.map(|p| p.to_path_buf()).unwrap_or_else(dsh_dir);
        // 两种布局：
        // - 内置/打包布局：<root>/lib/bin.js（lib 由 prepare-bundle 复制到顶层）
        // - 自动更新布局：<root>/node_modules/@deepseek-ai/dsh/lib/bin.js（标准 npm 安装，
        //   依赖解析依赖包内的嵌套 node_modules，不能复制到顶层）
        let dsh = {
            let flat = dsh_root.join("lib").join("bin.js");
            if flat.is_file() {
                flat
            } else {
                dsh_root
                    .join("node_modules")
                    .join("@deepseek-ai")
                    .join("dsh")
                    .join("lib")
                    .join("bin.js")
            }
        };
        if !node.exists() {
            return Err(format!("node 运行时缺失: {}", node.display()));
        }
        if !dsh.exists() {
            return Err(format!("dsh 包缺失: {}", dsh.display()));
        }

        let mut cmd = Command::new(&node);
        cmd.arg(&dsh)
            .arg("--profile")
            .arg("web")
            .arg("--port")
            .arg(port.to_string())
            .arg("--no-open")
            .current_dir(workspace)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(d) = data_dir {
            cmd.env("DSH_HOME", d);
        }

        // 注入包管理器环境：桌面应用从 Finder/LaunchAgent 启动时 PATH 通常只有
        // /usr/bin:/bin:/usr/sbin:/sbin，也不继承 shell 的 PNPM_HOME。插件市场
        // （dshmarket）因此可能命中旧版 pnpm（/usr/local/bin），其 store 布局与
        // profile 的记录不一致，更新插件时报 ERR_PNPM_UNEXPECTED_STORE。
        let (pnpm_home, path) = package_manager_env();
        if let Some(home) = &pnpm_home {
            cmd.env("PNPM_HOME", home);
        }
        cmd.env("PATH", path);

        let mut child = cmd.spawn().map_err(|e| format!("启动 dsh 失败: {e}"))?;

        // 日志：文件 + 内存尾部。每次启动写一段分隔标题，便于把启动失败对齐到时间线。
        self.logger.attach_file();
        self.logger
            .line(&format!("===== {} 启动 DSH 服务 =====", now_string()));
        self.logger.line(&format!("node: {}", node.display()));
        self.logger.line(&format!("dsh: {}", dsh.display()));
        self.logger.line(&format!("cwd: {workspace}"));
        self.logger
            .line(&format!("DSH_HOME: {}", data_dir.unwrap_or("(默认 ~/.dsh)")));
        self.logger.line(&format!("port: {port}"));
        self.logger.line(&format!("PID: {}", child.id()));

        // pid 文件：应用被强杀/覆盖安装后 RunEvent::Exit 不触发，sidecar 会成为孤儿，
        // 下次启动由 cleanup_stale_sidecar 据此回收。
        if let Some(parent) = pid_file_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(pid_file_path(), child.id().to_string());

        // stdout：逐行读取。dsh 会打印 `dsh web: http://127.0.0.1:PORT/?token=...` 的 URL 行，
        // 解析其中的认证 URL 存入 auth_url 槽（供 wait_ready / authenticated_url 使用）；
        // 同时持续排空管道并落日志，防止子进程写满 stdout 缓冲阻塞。
        let auth_url_slot = self.auth_url.clone();
        let out_log = self.logger.clone();
        if let Some(out) = child.stdout.take() {
            thread::spawn(move || {
                let reader = BufReader::new(out);
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(url) = extract_auth_url(&line) {
                        if let Ok(mut slot) = auth_url_slot.lock() {
                            if slot.is_none() {
                                *slot = Some(url);
                            }
                        }
                        out_log.line("dsh web URL 已就绪");
                    }
                    out_log.line(&line);
                }
                out_log.line("stdout 已关闭（sidecar 退出？）");
            });
        }
        // stderr 同样逐行落日志：dsh 的插件错误、端口冲突（EADDRINUSE）都在这里。
        let err_log = self.logger.clone();
        if let Some(err) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(err);
                for line in reader.lines().map_while(Result::ok) {
                    err_log.line(&format!("[stderr] {line}"));
                }
            });
        }

        self.child = Some(child);
        Ok(())
    }

    /// 等待 sidecar 就绪（dsh 打印出认证 URL 行），超时 30s 由调用方传入。
    /// 就绪判据：stdout 出现 `dsh web: http://...` 行——dsh 在服务绑定并打印 URL
    /// 后才打这行，因此它比 HTTP 探测更可靠（dsh >= 0.1.2 对无 token 请求返回 401，
    /// 不能再用"根路径返回 200"判据）。
    /// 每轮轮询同时检测子进程是否提前退出（如端口冲突导致 dsh 立即退出）。
    pub fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        if self.child.is_none() {
            return Err("DSH 服务未启动，无法等待就绪".to_string());
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            // 检测子进程是否提前退出（如端口冲突）
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let code = status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    return Err(format!(
                        "DSH 服务进程提前退出（exit code: {code}），可能端口被占用或启动失败。请重启服务。"
                    ));
                }
            }
            // URL 行出现 = 服务已就绪
            if let Ok(slot) = self.auth_url.lock() {
                if slot.is_some() {
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_millis(200));
        }
        Err(format!("等待 DSH 服务就绪超时（{timeout:?}）：未捕获到服务 URL 行"))
    }

    /// 已解析出的认证 URL（含 token，供主窗口导航）；未就绪或已停止时为 None。
    pub fn authenticated_url(&self) -> Option<String> {
        self.auth_url.lock().ok().and_then(|s| s.clone())
    }

    /// kill 整个进程树并等待退出（超时 5s 强杀）。
    /// macOS/Linux 用 pgrep 递归；Windows 用 taskkill /T /F。
    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            let pid = child.id();
            let _ = kill_tree(pid);
            // 只删属于自己的 pid 记录：若另一个实例已写入新 pid，不能误删
            if let Ok(text) = std::fs::read_to_string(pid_file_path()) {
                if text.trim() == pid.to_string() {
                    let _ = std::fs::remove_file(pid_file_path());
                }
            }
            self.logger.line("已停止 DSH 服务");
            let mut child = child;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() > deadline {
                            let _ = child.kill();
                            // 强杀后再回收一次，避免留下僵尸进程
                            let _ = child.wait();
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break,
                }
            }
        }
        // 进程已停：清空认证 URL（旧 token 随旧进程作废）
        if let Ok(mut slot) = self.auth_url.lock() {
            *slot = None;
        }
    }
}

/// 从 dsh 的 stdout 行中提取认证 URL。
/// dsh 就绪时打印 `dsh web: <url>`，其中 <url> 可能是：
/// - dsh >= 0.1.2：`http://127.0.0.1:PORT/?token=<base64url>`（进程级认证 token）
/// - dsh 0.1.1：`http://127.0.0.1:PORT`（无 token）
/// 可能附带 ` (LAN: <url>)` 后缀（首个 URL 是回环地址，取它）。
pub fn extract_auth_url(line: &str) -> Option<String> {
    const PREFIX: &str = "dsh web: ";
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix(PREFIX)?;
    // 取首个以 http:// 开头的空白分隔 token（跳过 LAN 括注）
    let url = rest.split_whitespace().find(|t| t.starts_with("http://"))?;
    Some(url.to_string())
}

/// 应用退出时清理 sidecar：Child drop 不会 kill 子进程，
/// 不实现 Drop 会让 dsh 变成孤儿进程继续运行。
impl Drop for SidecarManager {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 平台相关的进程树 kill
fn kill_tree(pid: u32) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .status()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        // 递归 kill 子进程再 kill 自身
        let out = Command::new("pgrep")
            .args(["-P", &pid.to_string()])
            .output();
        if let Ok(out) = out {
            let s = String::from_utf8_lossy(&out.stdout);
            for line in s.lines() {
                if let Ok(child_pid) = line.trim().parse::<u32>() {
                    let _ = kill_tree(child_pid);
                }
            }
        }
        let _ = Command::new("kill").arg(pid.to_string()).status();
        Ok(())
    }
}

impl Default for SidecarManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_layout_resolves_to_resources() {
        let exe = Path::new("/Applications/DSH 桌面版.app/Contents/MacOS/dsh-desktop");
        let dir = resource_dir_for(exe);
        assert_eq!(dir, Path::new("/Applications/DSH 桌面版.app/Contents/Resources"));
    }

    #[test]
    fn windows_layout_is_exe_dir() {
        // 用正斜杠形式的 Windows 路径，保证非 Windows 平台也能按多组件路径解析
        let exe = Path::new("C:/Program Files/DSH 桌面版/dsh-desktop.exe");
        let dir = resource_dir_for(exe);
        assert_eq!(dir, Path::new("C:/Program Files/DSH 桌面版"));
    }

    #[test]
    fn dev_layout_is_exe_dir() {
        let exe = Path::new("/tmp/dsh-desktop/target/debug/dsh-desktop");
        let dir = resource_dir_for(exe);
        assert_eq!(dir, Path::new("/tmp/dsh-desktop/target/debug"));
    }

    #[test]
    fn find_resource_dir_matches_content() {
        // 构造临时目录树：lib/<product>/node/node + lib/<product>/dsh/lib/bin.js
        let tmp = std::env::temp_dir().join(format!("dsh-desktop-res-test-{}", std::process::id()));
        let product = tmp.join("lib").join("DSH 桌面版");
        std::fs::create_dir_all(product.join("node")).unwrap();
        std::fs::create_dir_all(product.join("dsh").join("lib")).unwrap();
        std::fs::write(product.join("node").join("node"), "x").unwrap();
        std::fs::write(product.join("dsh").join("lib").join("bin.js"), "x").unwrap();

        let found = find_resource_dir(&tmp.join("lib"));
        assert_eq!(found, Some(product));

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn find_resource_dir_ignores_empty_dirs() {
        let tmp = std::env::temp_dir().join(format!("dsh-desktop-res-test2-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("lib").join("empty")).unwrap();
        std::fs::write(tmp.join("lib").join("some-file"), "x").unwrap();

        let found = find_resource_dir(&tmp.join("lib"));
        assert_eq!(found, None);

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn paths_point_to_resources() {
        assert!(node_binary().to_string_lossy().ends_with("node") || node_binary().to_string_lossy().ends_with("node.exe"));
        assert!(dsh_dir().to_string_lossy().contains("dsh"));
        assert!(profile_dir().to_string_lossy().contains("profile"));
    }

    #[test]
    fn kill_nonexistent_pid_is_ok() {
        // 不存在的 pid：kill_tree 应返回 Ok 或不 panic
        let _ = kill_tree(999_999);
    }

    #[test]
    fn extract_auth_url_parses_token_url() {
        // dsh >= 0.1.2：带进程 token 的 URL
        let line = "dsh web: http://127.0.0.1:3182/?token=f-vvGapnmbyzCiKPnekk912uCxwe2Wmnr-vD97y5D_8";
        assert_eq!(
            extract_auth_url(line),
            Some("http://127.0.0.1:3182/?token=f-vvGapnmbyzCiKPnekk912uCxwe2Wmnr-vD97y5D_8".to_string())
        );
    }

    #[test]
    fn extract_auth_url_parses_plain_url() {
        // dsh 0.1.1：无 token 的 URL
        let line = "dsh web: http://127.0.0.1:3080";
        assert_eq!(extract_auth_url(line), Some("http://127.0.0.1:3080".to_string()));
    }

    #[test]
    fn extract_auth_url_ignores_lan_suffix() {
        // LAN 括注只作展示，不应混入回环 URL
        let line = "dsh web: http://127.0.0.1:3182/?token=abc (LAN: http://192.168.1.5:3182/?token=abc)";
        assert_eq!(
            extract_auth_url(line),
            Some("http://127.0.0.1:3182/?token=abc".to_string())
        );
    }

    #[test]
    fn extract_auth_url_rejects_other_lines() {
        assert_eq!(extract_auth_url("some random log line"), None);
        assert_eq!(extract_auth_url(""), None);
        assert_eq!(extract_auth_url("dsh web: "), None);
        assert_eq!(extract_auth_url("https://127.0.0.1:3182/?token=x"), None); // 无前缀
    }

    #[test]
    fn extract_auth_url_trims_leading_whitespace() {
        let line = "   dsh web: http://127.0.0.1:3080";
        assert_eq!(extract_auth_url(line), Some("http://127.0.0.1:3080".to_string()));
    }

    #[test]
    fn logger_keeps_bounded_tail() {
        let logger = Logger::new();
        for i in 0..450 {
            logger.line(&format!("line {i}"));
        }
        let tail = logger.tail(5);
        assert_eq!(tail.len(), 5, "尾部条数应被请求量限制");
        assert!(tail.last().unwrap().ends_with("line 449"));
        assert_eq!(logger.tail(1000).len(), 400, "内存缓冲上限 400 行");
    }

    #[test]
    fn logger_truncates_long_lines() {
        let logger = Logger::new();
        logger.line(&"x".repeat(3000));
        let tail = logger.tail(1);
        assert_eq!(tail.len(), 1);
        assert!(tail[0].chars().count() < 700, "超长行应被截断，实际 {}", tail[0].chars().count());
    }

    #[test]
    fn logger_lines_carry_elapsed_prefix() {
        let logger = Logger::new();
        logger.line("hello");
        let tail = logger.tail(1);
        assert!(tail[0].starts_with('[') && tail[0].ends_with("hello"), "{}", tail[0]);
    }

    #[test]
    fn log_paths_are_under_expected_roots() {
        assert!(log_file_path().to_string_lossy().ends_with("sidecar.log"));
        assert!(data_root().to_string_lossy().contains("dsh-desktop"));
    }
}

/// 自动发现 pnpm 位置并构造 sidecar 的 PATH / PNPM_HOME。
///
/// 搜索顺序刻意与插件市场（dshmarket）的 `toolSearchDirs` 对齐：PNPM_HOME 优先，
/// 其次是 nvm 各版本的 bin、pnpm 独立安装目录、Homebrew 与 /usr/local。
/// 选中第一个真正可执行 `pnpm` 的目录，避免命中版本不符的旧 pnpm
/// （store 布局 v10/v11 不同，会触发 ERR_PNPM_UNEXPECTED_STORE）。
///
/// 返回 `(PNPM_HOME, PATH)`；找不到 pnpm 时 PNPM_HOME 为 None，PATH 仍会补上
/// 应用内置 node 目录，至少保证 node/npm 可用。
fn package_manager_env() -> (Option<std::path::PathBuf>, std::ffi::OsString) {
    use std::path::PathBuf;

    let mut candidates: Vec<PathBuf> = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    // 1) 已显式设置的 PNPM_HOME 最可信
    if let Some(v) = std::env::var_os("PNPM_HOME") {
        candidates.push(PathBuf::from(v));
    }
    if let Some(home) = &home {
        // 2) nvm：各 node 版本的 bin（pnpm 常随 node 一起装）
        let nvm = home.join(".nvm").join("versions").join("node");
        if let Ok(entries) = std::fs::read_dir(&nvm) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.join("pnpm").exists())
                .collect();
            // 版本目录名排序，优先较新版本
            dirs.sort();
            dirs.reverse();
            candidates.extend(dirs);
        }
        // 3) pnpm 独立安装（installer 默认位置）
        candidates.push(home.join("Library").join("pnpm"));
        candidates.push(home.join(".local").join("bin"));
        candidates.push(home.join(".local").join("share").join("pnpm"));
    }
    // 4) 系统级位置
    candidates.push(PathBuf::from("/opt/homebrew/bin"));
    candidates.push(PathBuf::from("/usr/local/bin"));

    let pnpm_home = candidates
        .into_iter()
        .find(|dir| dir.join("pnpm").exists());

    // PATH：应用内置 node 目录 + pnpm 目录 + 继承的 PATH（保持原有查找能力）
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(dir) = node_binary().parent() {
        parts.push(dir.to_path_buf());
    }
    if let Some(dir) = &pnpm_home {
        parts.push(dir.clone());
    }
    for p in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if !parts.contains(&p) {
            parts.push(p);
        }
    }
    let path = std::env::join_paths(parts).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default());
    (pnpm_home, path)
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn path_starts_with_node_and_pnpm_dirs_when_present() {
        let (pnpm_home, path) = package_manager_env();
        let parts: Vec<_> = std::env::split_paths(&path).collect();
        assert!(!parts.is_empty(), "PATH 不应为空");
        // 应用/开发时的 node 目录必须在最前，保证 sidecar 用同一运行时
        if let Some(node_dir) = node_binary().parent() {
            assert_eq!(parts[0], node_dir);
        }
        if let Some(home) = pnpm_home {
            assert_eq!(parts[1], home, "pnpm 目录应紧随 node 目录");
        }
    }
}
