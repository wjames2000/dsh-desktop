// Tauri v2 IPC：@tauri-apps/api 的 invoke
// 注意：本应用没有 npm 依赖（纯 HTML/JS），用 window.__TAURI__.core.invoke
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let currentConfig = null;

// 启动进度：后端 boot-sequence 通过 boot-progress / boot-error 事件推送。
// 首次启动要初始化 profile、加载 6+ 插件，实测 20–60 秒，因此附加已用秒数，
// 超过 30 秒给一句解释，避免用户以为卡死。
let bootBase = '正在准备…';
let bootIsError = false;
let bootStartedAt = null;
let bootTicker = null;

function paintBootStatus() {
  const el = document.getElementById('boot-status');
  if (!el) return;
  let text = bootBase;
  if (!bootIsError && bootStartedAt) {
    const secs = Math.floor((Date.now() - bootStartedAt) / 1000);
    text += `（已用 ${secs} 秒）`;
    if (secs >= 30) text += '，首次启动需要加载插件，可能需要 1 分钟以上，请稍候';
  }
  el.textContent = text;
  el.classList.toggle('error', bootIsError);
}

function setBootStatus(text, isError) {
  bootBase = String(text);
  bootIsError = !!isError;
  if (!bootStartedAt) bootStartedAt = Date.now();
  if (bootIsError) {
    if (bootTicker) { clearInterval(bootTicker); bootTicker = null; }
    // 启动失败时自动拉取 sidecar 最近日志：端口冲突等根因只在日志里
    refreshSidecarLog();
  } else if (!bootTicker) {
    bootTicker = setInterval(paintBootStatus, 1000);
  }
  paintBootStatus();
}

listen('boot-progress', (event) => setBootStatus(String(event.payload)));
listen('boot-error', (event) => setBootStatus(String(event.payload), true));

// sidecar 日志（设置页展示）：路径 + 末尾 N 行
async function refreshSidecarLog() {
  const pre = document.getElementById('sidecar-log');
  const pathEl = document.getElementById('log-path');
  if (!pre) return;
  try {
    const info = await invoke('get_sidecar_log', { lines: 80 });
    if (pathEl) pathEl.textContent = info.path ? `日志文件：${info.path}` : '';
    const lines = info.lines || [];
    pre.textContent = lines.length ? lines.join('\n') : '（暂无日志）';
    pre.scrollTop = pre.scrollHeight;
  } catch (e) {
    pre.textContent = '读取日志失败: ' + e;
  }
}

// 运行时信息：显示当前使用的 dsh 版本（内置 or 自动更新）
async function refreshRuntimeInfo() {
  const el = document.getElementById('runtime-version');
  if (!el) return;
  try {
    const info = await invoke('get_runtime_info');
    const builtin = info.builtin_version || '未知';
    const runtime = info.runtime_version || '未知';
    el.textContent = info.from_update
      ? `${runtime}（自动更新）`
      : `${runtime}（内置）`;
    el.title = `内置版本: ${builtin}\n运行时目录: ${info.runtime_dir || '-'}`;
  } catch (e) {
    el.textContent = '读取失败: ' + e;
  }
}

async function refresh() {
  try {
    currentConfig = await invoke('get_config');
  } catch (e) {
    document.getElementById('save-status').textContent = '读取配置失败: ' + e;
    currentConfig = null;
  }
  if (!currentConfig) return;
  document.getElementById('workspace-value').textContent =
    currentConfig.workspace_dir || '未设置（首次启动时选择）';
  document.getElementById('datadir-value').textContent =
    currentConfig.data_dir || '默认 (~/.dsh)';
  document.getElementById('port-input').value = currentConfig.port;
  document.getElementById('autostart-check').checked = currentConfig.autostart;
  document.getElementById('tray-check').checked = currentConfig.minimize_to_tray;
  document.getElementById('check-update-check').checked = currentConfig.check_updates_on_start;
}

async function save(partial) {
  if (!currentConfig) {
    document.getElementById('save-status').textContent = '配置未就绪，请稍后重试';
    return;
  }
  const next = { ...currentConfig, ...partial };
  try {
    await invoke('set_config', { cfg: next });
    currentConfig = next;
    document.getElementById('save-status').textContent = '已保存（部分设置下次启动生效）';
  } catch (e) {
    document.getElementById('save-status').textContent = '保存失败: ' + e;
  }
}

document.getElementById('choose-workspace').addEventListener('click', async () => {
  const picked = await invoke('choose_workspace');
  if (picked) { await save({ workspace_dir: picked }); await refresh(); }
});

document.getElementById('choose-datadir').addEventListener('click', async () => {
  const picked = await invoke('choose_workspace');
  if (picked) { await save({ data_dir: picked }); await refresh(); }
});

document.getElementById('reset-datadir').addEventListener('click', async () => {
  await save({ data_dir: null }); await refresh();
});

document.getElementById('port-input').addEventListener('change', (e) => {
  const v = Number(e.target.value);
  save({ port: Number.isFinite(v) && v > 0 ? v : 0 });
});

document.getElementById('autostart-check').addEventListener('change', (e) => {
  save({ autostart: e.target.checked });
});

document.getElementById('tray-check').addEventListener('change', (e) => {
  save({ minimize_to_tray: e.target.checked });
});

document.getElementById('check-update-check').addEventListener('change', (e) => {
  save({ check_updates_on_start: e.target.checked });
});

document.getElementById('check-update-now').addEventListener('click', async () => {
  const status = document.getElementById('update-status');
  const btn = document.getElementById('check-update-now');
  // 检查期间禁用按钮，防止并发触发多次下载安装
  btn.disabled = true;
  status.textContent = '正在检查…';
  try {
    const result = await invoke('check_for_updates');
    status.textContent = result || '已是最新版本';
  } catch (e) {
    status.textContent = '检查失败: ' + e;
  } finally {
    btn.disabled = false;
  }
});

document.getElementById('restart-service').addEventListener('click', async () => {
  const status = document.getElementById('service-status');
  status.textContent = '正在重启服务…';
  try {
    const url = await invoke('restart_service');
    status.textContent = `服务已重启：${url}`;
  } catch (e) {
    status.textContent = '重启失败: ' + e;
  }
});

document.getElementById('refresh-log').addEventListener('click', refreshSidecarLog);

document.getElementById('quit-app').addEventListener('click', async () => {
  try {
    await invoke('quit_app');
  } catch (e) {
    document.getElementById('save-status').textContent = '退出失败: ' + e;
  }
});

refresh();
refreshRuntimeInfo();
refreshSidecarLog();
