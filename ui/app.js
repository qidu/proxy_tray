// Frontend for the tray window. Everything goes through Tauri's IPC:
//   window.__TAURI__.core.invoke  -> the commands in src-tauri/src/lib.rs
//   window.__TAURI__.event.listen -> proxy://status, proxy://notification, proxy://export
//
// There is no polling: the Rust core forwards the proxy's own 1 s stats.tick.
// Nothing here talks to the proxy directly — the core owns that channel.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

/** Keys that live alongside models in a [models.*] category but are not models. */
const RESERVED_CATEGORY_KEYS = new Set(['upstream_mode', 'base_url', 'api_key', 'mode', 'base', 'key']);

/** Whether the proxy is running, as of the last status render. */
let running = false;
let lastStatus = null;
let lastUpdatedAt = null;

/** Lines kept in the LOG section; older lines are dropped so a chatty proxy
 *  cannot grow the DOM without bound. */
const LOG_LINES = 100;
const logLines = [];

/** Show an error. Failures are never swallowed — they land on screen. */
function fail(where, err) {
  const message = `${where}: ${err && err.message ? err.message : err}`;
  console.error(message);
  $('error').textContent = message;
  $('error').hidden = false;
}

function clearError() {
  $('error').hidden = true;
}

/** Toast notification for non-critical feedback (copy success, export done, etc.) */
function toast(message, type = 'info') {
  // Remove existing toasts
  const existing = document.querySelector('.toast');
  if (existing) existing.remove();

  const el = document.createElement('div');
  el.className = `toast toast-${type}`;
  el.setAttribute('role', 'status');
  el.setAttribute('aria-live', 'polite');
  el.textContent = message;
  document.body.appendChild(el);

  // Animate in
  requestAnimationFrame(() => el.classList.add('show'));

  // Auto-dismiss
  setTimeout(() => {
    el.classList.remove('show');
    setTimeout(() => el.remove(), 200);
  }, 3000);
}

/** Invoke a command with optional button loading state. */
async function run(where, command, args, buttonEl = null) {
  clearError();
  let loadingRemoved = false;

  const setLoading = (loading) => {
    if (!buttonEl) return;
    if (loading) {
      buttonEl.classList.add('loading');
      buttonEl.disabled = true;
      const span = buttonEl.querySelector('span');
      if (span) span.dataset.originalText = span.textContent;
    } else {
      buttonEl.classList.remove('loading');
      buttonEl.disabled = false;
      const span = buttonEl.querySelector('span');
      if (span && span.dataset.originalText) {
        span.textContent = span.dataset.originalText;
        delete span.dataset.originalText;
      }
    }
  };

  setLoading(true);
  try {
    await invoke(command, args);
    loadingRemoved = true;
    setLoading(false);
  } catch (err) {
    loadingRemoved = true;
    setLoading(false);
    fail(where, err);
  }
}

/** Format milliseconds as a compact duration with h/m/s units. */
function formatUptime(uptimeMs) {
  const totalSeconds = Math.floor(uptimeMs / 1000);
  if (totalSeconds < 60) {
    return `${totalSeconds}s`;
  }
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  if (minutes < 60) {
    return seconds > 0 ? `${minutes}m${seconds}s` : `${minutes}m`;
  }
  const hours = Math.floor(minutes / 60);
  const remainingMinutes = minutes % 60;
  return remainingMinutes > 0 ? `${hours}h${remainingMinutes}m` : `${hours}h`;
}

function renderEndpoint() {
  if (!lastStatus) return;
  const status = lastStatus;
  const updated = running && lastUpdatedAt
    ? `status update at ${lastUpdatedAt.toLocaleTimeString()}`
    : null;
  $('endpoint').textContent = [
    status.pid ? `pid ${status.pid}` : null,
    status.uptimeMs !== undefined ? `uptime ${formatUptime(status.uptimeMs)}` : null,
    updated,
    status.version ? `Ver ${status.version}` : null,
  ]
    .filter(Boolean)
    .join(' · ');
}

function renderStatus(status) {
  running = Boolean(status && status.running);
  lastStatus = status;
  const reloadError = (status && status.reloadError) || '';
  const error = (status && status.error) || '';
  const activeRequests = status && status.activeRequests ? Number(status.activeRequests) : 0;
  const isServing = running && activeRequests > 0;

  $('dot').className = `dot ${error || reloadError ? 'error' : running ? 'running' : 'stopped'}${isServing ? ' serving' : ''}`;
  $('headline').textContent = running ? `Proxy running on: ${status.port}` : 'Stopped';
  renderEndpoint();

  // Update toggle button with square icon for Stop and triangle icon for Start
  const toggleBtn = $('toggle');
  if (running) {
    toggleBtn.classList.add('running');
    toggleBtn.setAttribute('aria-label', 'Stop proxy');
    toggleBtn.innerHTML = `
      <svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>
      <span>Stop</span>
    `;
  } else {
    toggleBtn.classList.remove('running');
    toggleBtn.setAttribute('aria-label', 'Start proxy');
    toggleBtn.innerHTML = `
      <svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><polygon points="5 3 19 12 5 21 5 3"/></svg>
      <span>Start</span>
    `;
  }

  if (status) {
    $('config-path').textContent = configPathText(status);
  }
  if (status && status.activeRequests !== undefined) {
    $('active').textContent = status.activeRequests;
  }
  if (error) {
    fail('status', error);
  } else if (reloadError) {
    fail('reload config', reloadError);
  }

  $('reload-error').textContent = reloadError;
  $('reload-error').hidden = !reloadError;

  // Hide config path when config-note is visible (avoids duplicate path display)
  const configNote = $('config-note');
  const configPath = $('config-path');
  if (configNote && !configNote.hidden) {
    configPath.style.display = 'none';
  } else {
    configPath.style.display = '';
  }
}

/** Normalize path separators to forward slashes for consistent display. */
function normalizePath(path) {
  return path.replace(/\\/g, '/');
}

/**
 * What the Config section shows: the path handed to the proxy, or — when none
 * was resolved — the two places the proxy's own resolver would look instead
 * (doc §7), so the user knows where to drop a config.
 */
function configPathText(status) {
  if (status.configPath) {
    return normalizePath(status.configPath);
  }
  const candidates = [
    status.cwd ? `${normalizePath(status.cwd)}/proxy_config.toml` : null,
    status.homeConfigPath ? normalizePath(status.homeConfigPath) : '~/.config/model-proxy-v3/proxy_config.toml',
  ].filter(Boolean);
  return ['not configured — the proxy will look in:', ...candidates].join('\n');
}

/** Models in [models.*], summed across categories; aliases are separate. */
function countModels(payload) {
  let models = 0;
  for (const [categoryName, category] of Object.entries(payload.models || {})) {
    if (categoryName === 'passthrough' || !category || Array.isArray(category)) continue;
    models += Object.keys(category).filter((key) => !RESERVED_CATEGORY_KEYS.has(key)).length;
  }
  const aliases =
    Object.keys(payload.composite || {}).length + Object.keys(payload.schedule || {}).length;
  return { models, aliases };
}

async function refresh() {
  try {
    const status = await invoke('proxy_status');
    renderStatus(status);

    // Initialize token count and last-updated from status
    if (status.tokensTotal !== undefined) {
      lastTokenCount = Number(status.tokensTotal);
      $('tokens').textContent = lastTokenCount.toLocaleString();
    }
    updateLastUpdated();

    if (!status.running) {
      $('models').textContent = '—';
      return;
    }

    const payload = await invoke('rpc_call', { method: 'models.list', params: {} });
    const { models, aliases } = countModels(payload);
    $('models').textContent = aliases ? `${models} + ${aliases}` : String(models);
    $('models').title = `${models} models, ${aliases} aliases`;
  } catch (err) {
    fail('refresh', err);
  }
}

/**
 * The proxy's poll-and-diff emits one `config.changed` on its first tick even
 * though nothing changed (its previous mtime starts at -1), so the first one is
 * not a change and must not be reported as one.
 */
let sawFirstConfigTick = false;

// Token counter animation state
let lastTokenCount = 0;
let tokenAnimationFrame = null;

function onNotification(frame) {
  const params = frame.params || {};
  switch (frame.method) {
    case 'stats.tick': {
      const activeRequests = Number(params.activeRequests);
      const tokensTotal = Number(params.tokensTotal);

      // Animate token counter (count up)
      animateTokenCounter(tokensTotal);

      $('active').textContent = activeRequests;

      // Update the serving indicator on the dot
      const dot = $('dot');
      const activeEl = $('active');
      const activeCard = activeEl ? activeEl.closest('.stat-card') : null;
      if (running && activeRequests > 0) {
        dot.classList.add('serving');
        if (activeCard) activeCard.classList.add('pulse');
      } else {
        dot.classList.remove('serving');
        if (activeCard) activeCard.classList.remove('pulse');
      }

      // Update last updated timestamp
      updateLastUpdated();

      break;
    }
    case 'config.changed': {
      if (!sawFirstConfigTick) {
        sawFirstConfigTick = true;
        break;
      }
      // The running proxy still holds the old config until Reload is pressed.
      const at = new Date(params.mtime).toLocaleTimeString();
      $('config-note').textContent = `${normalizePath(params.path)} changed on disk at ${at} — press Reload config`;
      $('config-note').hidden = false;
      break;
    }
    default:
      console.debug('unhandled notification', frame.method, params);
  }
}

/** Animate token counter with a smooth count-up effect. */
function animateTokenCounter(target) {
  const el = $('tokens');
  if (!el) return;

  // Cancel any existing animation
  if (tokenAnimationFrame) {
    cancelAnimationFrame(tokenAnimationFrame);
  }

  const start = lastTokenCount;
  const duration = 600; // ms
  const startTime = performance.now();

  function tick(now) {
    const progress = Math.min((now - startTime) / duration, 1);
    // Ease out cubic
    const eased = 1 - Math.pow(1 - progress, 3);
    const current = Math.round(start + (target - start) * eased);
    el.textContent = current.toLocaleString();

    if (progress < 1) {
      tokenAnimationFrame = requestAnimationFrame(tick);
    } else {
      lastTokenCount = target;
      tokenAnimationFrame = null;
    }
  }

  tokenAnimationFrame = requestAnimationFrame(tick);
}

/** Record freshness and show it alongside uptime in the status header. */
function updateLastUpdated() {
  lastUpdatedAt = new Date();
  renderEndpoint();
}

function onExport(event) {
  const { kind, output, error } = event.payload;
  const el = $('export-output');
  el.textContent = output || '(no output)';
  el.classList.remove('empty');
  if (error) {
    fail(`export (${kind})`, error);
  } else {
    toast(`Exported ${kind} config`, 'success');
  }
}

/** Append one line to the LOG section, capped and scrolled to the bottom. */
function appendLog(line) {
  logLines.push(line);
  if (logLines.length > LOG_LINES) {
    logLines.splice(0, logLines.length - LOG_LINES);
  }
  const el = $('log');
  el.classList.remove('empty');
  el.textContent = logLines.join('\n');
  el.scrollTop = el.scrollHeight;
}

/** Copy a section's text to the clipboard. Failures are never swallowed. */
async function copySection(where, el) {
  if (!navigator.clipboard || !navigator.clipboard.writeText) {
    fail(where, 'clipboard API unavailable');
    return;
  }
  try {
    await navigator.clipboard.writeText(el.textContent);
  } catch (err) {
    fail(where, err);
    throw err; // Re-throw so caller can handle
  }
}

/** Empty a section back to its placeholder and collapse it (`.empty`). */
function clearSection(el, placeholder) {
  el.textContent = placeholder;
  el.classList.add('empty');
}

$('toggle').addEventListener('click', () =>
  run('toggle', running ? 'proxy_stop' : 'proxy_start', undefined, $('toggle')),
);
$('restart').addEventListener('click', () => run('restart', 'proxy_restart', undefined, $('restart')));
$('reload').addEventListener('click', async () => {
  await run('reload config', 'reload_config', undefined, $('reload'));
  await Promise.all([refresh(), loadModels()]);
});
$('dashboard').addEventListener('click', () => run('open dashboard', 'open_dashboard', undefined, $('dashboard')));
$('export-pi').addEventListener('click', () => run('export (Pi)', 'export_provider', { kind: 'pi' }, $('export-pi')));
$('export-openclaw').addEventListener('click', () =>
  run('export (OpenClaw)', 'export_provider', { kind: 'openclaw' }, $('export-openclaw')),
);
$('export-dsh').addEventListener('click', () =>
  run('export (DSH)', 'export_provider', { kind: 'dsh' }, $('export-dsh')),
);

$('export-copy').addEventListener('click', async () => {
  await copySection('copy export', $('export-output'));
  toast('Export output copied', 'success');
});
$('export-clear').addEventListener('click', () => {
  clearSection($('export-output'), 'No export yet.');
  toast('Export output cleared', 'info');
});
$('log-copy').addEventListener('click', async () => {
  await copySection('copy log', $('log'));
  toast('Log copied', 'success');
});
$('log-clear').addEventListener('click', () => {
  logLines.length = 0;
  clearSection($('log'), 'No log yet.');
  toast('Log cleared', 'info');
});

// Model checklist logic
let modelsCache = [];
let selectedModelIds = new Set();

async function loadModels() {
  if (!running) {
    setModelListState('disabled', 'Proxy not running');
    $('test-model').disabled = true;
    $('model-search').disabled = true;
    return;
  }

  try {
    setModelListState('loading');
    $('models-refresh').disabled = true;
    $('models-refresh').textContent = 'Loading…';

    const payload = await invoke('rpc_call', { method: 'models.list', params: {} });
    modelsCache = [];

    // Flatten all models from all categories
    for (const [categoryName, category] of Object.entries(payload.models || {})) {
      if (categoryName === 'passthrough' || !category || Array.isArray(category)) continue;
      for (const [modelKey, modelValue] of Object.entries(category)) {
        if (RESERVED_CATEGORY_KEYS.has(modelKey)) continue;
        const alias = Array.isArray(modelValue) ? modelValue[0] || '' : (modelValue || '');
        const base = Array.isArray(modelValue) ? modelValue[1] || '' : '';
        modelsCache.push({ id: modelKey, alias, base, category: categoryName });
      }
    }

    // Also include composite aliases
    for (const [aliasName, targets] of Object.entries(payload.composite || {})) {
      modelsCache.push({ id: aliasName, alias: aliasName, base: '', category: 'composite', isAlias: true });
    }

    // And schedule aliases
    for (const [aliasName, targets] of Object.entries(payload.schedule || {})) {
      modelsCache.push({ id: aliasName, alias: aliasName, base: '', category: 'schedule', isAlias: true });
    }

    // Preserve valid selections
    selectedModelIds = new Set([...selectedModelIds].filter(id => modelsCache.some(m => m.id === id)));

    renderModelList();
    updateModelCount();
    $('model-search').disabled = false;
    $('model-list').style.display = '';
    $('model-empty').hidden = modelsCache.length > 0;
    $('test-model').disabled = selectedModelIds.size === 0;
  } catch (err) {
    fail('load models', err);
    setModelListState('error', 'Failed to load models');
    $('test-model').disabled = true;
    $('model-search').disabled = true;
  } finally {
    $('models-refresh').disabled = false;
    $('models-refresh').textContent = 'Refresh';
  }
}

function setModelListState(state, message) {
  const list = $('model-list');
  const empty = $('model-empty');
  const search = $('model-search');

  switch (state) {
    case 'disabled':
      list.style.display = 'none';
      empty.hidden = false;
      empty.textContent = message;
      search.disabled = true;
      search.value = '';
      break;
    case 'loading':
      list.style.display = 'none';
      empty.hidden = false;
      empty.textContent = 'Loading models…';
      search.disabled = true;
      break;
    case 'error':
      list.style.display = 'none';
      empty.hidden = false;
      empty.textContent = message;
      search.disabled = true;
      break;
  }
}

function renderModelList() {
  const list = $('model-list');
  const searchTerm = $('model-search').value.toLowerCase().trim();

  const filtered = modelsCache.filter(model => {
    if (!searchTerm) return true;
    const haystack = `${model.id} ${model.alias || ''} ${model.category} ${model.base || ''}`.toLowerCase();
    return haystack.includes(searchTerm);
  });

  list.innerHTML = '';

  if (filtered.length === 0) {
    list.style.display = 'none';
    $('model-empty').hidden = false;
    $('model-empty').textContent = searchTerm ? 'No models match your filter' : 'No models available';
    return;
  }

  list.style.display = '';
  $('model-empty').hidden = true;

  for (const model of filtered) {
    const isSelected = selectedModelIds.has(model.id);
    const item = document.createElement('div');
    item.className = `model-item${isSelected ? ' selected' : ''}`;
    item.role = 'option';
    item.setAttribute('aria-selected', isSelected);
    item.dataset.modelId = model.id;
    item.tabIndex = 0;

    const label = model.alias && model.alias !== model.id ? `${model.id} (${model.alias})` : model.id;

    item.innerHTML = `
      <input type="checkbox" ${isSelected ? 'checked' : ''} aria-label="Select ${label}">
      <div class="model-item-info">
        <span class="model-item-label">${escapeHtml(label)}</span>
        <div class="model-item-meta">
          <span class="model-item-category">${escapeHtml(model.category)}</span>
          ${model.isAlias ? '<span class="model-item-alias-flag">alias</span>' : ''}
          ${model.base ? `<span class="model-item-base">${escapeHtml(model.base)}</span>` : ''}
        </div>
      </div>
    `;

    item.addEventListener('click', (e) => {
      if (e.target.type === 'checkbox') return; // Let checkbox handle itself
      const checkbox = item.querySelector('input[type="checkbox"]');
      checkbox.checked = !checkbox.checked;
      toggleModelSelection(model.id, checkbox.checked);
    });

    item.querySelector('input[type="checkbox"]').addEventListener('change', (e) => {
      toggleModelSelection(model.id, e.target.checked);
    });

    // Keyboard support
    item.addEventListener('keydown', (e) => {
      if (e.key === ' ' || e.key === 'Enter') {
        e.preventDefault();
        const checkbox = item.querySelector('input[type="checkbox"]');
        checkbox.checked = !checkbox.checked;
        toggleModelSelection(model.id, checkbox.checked);
      } else if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        const items = list.querySelectorAll('.model-item');
        const currentIndex = Array.from(items).indexOf(item);
        let nextIndex = currentIndex + (e.key === 'ArrowDown' ? 1 : -1);
        if (nextIndex < 0) nextIndex = items.length - 1;
        if (nextIndex >= items.length) nextIndex = 0;
        items[nextIndex].focus();
      } else if (e.key === 'Home') {
        e.preventDefault();
        const items = list.querySelectorAll('.model-item');
        if (items.length) items[0].focus();
      } else if (e.key === 'End') {
        e.preventDefault();
        const items = list.querySelectorAll('.model-item');
        if (items.length) items[items.length - 1].focus();
      }
    });

    list.appendChild(item);
  }
}

function toggleModelSelection(modelId, selected) {
  const item = $(`model-list`).querySelector(`[data-model-id="${modelId}"]`);
  if (!item) return;

  if (selected) {
    selectedModelIds.add(modelId);
    item.classList.add('selected');
  } else {
    selectedModelIds.delete(modelId);
    item.classList.remove('selected');
  }
  item.setAttribute('aria-selected', selected);
  item.querySelector('input[type="checkbox"]').checked = selected;

  $('test-model').disabled = selectedModelIds.size === 0;
  updateModelCount();
}

function updateModelCount() {
  const total = modelsCache.length;
  const selected = selectedModelIds.size;
  const searchTerm = $('model-search').value.trim();

  if (searchTerm) {
    const filtered = modelsCache.filter(model => {
      const haystack = `${model.id} ${model.alias || ''} ${model.category} ${model.base || ''}`.toLowerCase();
      return haystack.includes(searchTerm.toLowerCase());
    });
    $('model-count').textContent = `${selected}/${filtered.length} selected (${total} total)`;
  } else {
    $('model-count').textContent = `${selected}/${total} selected`;
  }
}

function escapeHtml(text) {
  const div = document.createElement('div');
  div.textContent = text;
  return div.innerHTML;
}

// Search filter
$('model-search').addEventListener('input', () => {
  renderModelList();
  updateModelCount();
});

/** Re-run the selection on this cadence while "Pin 300s" stays checked. */
const PIN_INTERVAL_MS = 300_000;

/** Maximum time (ms) to wait for a single model test before timing out. */
const TEST_TIMEOUT_MS = 60_000;

/** Set while a test pass is in flight so a pinned tick cannot overlap it. */
let testingInProgress = false;
let pinTimer = null;

async function testSelectedModel() {
  // A 300s tick fires unconditionally; skip it if a pass is still running.
  if (testingInProgress) return;

  const modelIds = Array.from(selectedModelIds);
  if (!modelIds.length) return;

  testingInProgress = true;
  const btn = $('test-model');
  const btnText = btn.querySelector('span') || btn;
  const resultEl = $('model-test-result');

  btn.disabled = true;
  btnText.textContent = 'Testing…';
  resultEl.hidden = true;
  resultEl.textContent = '';
  resultEl.className = 'empty';

  const allResults = [];

  for (let i = 0; i < modelIds.length; i++) {
    const modelId = modelIds[i];
    const startTime = Date.now();
    const timerInterval = setInterval(() => {
      const elapsed = ((Date.now() - startTime) / 1000).toFixed(1);
      resultEl.hidden = false;
      resultEl.className = 'testing';
      resultEl.textContent = `Testing ${modelId} (${i + 1}/${modelIds.length})… ${elapsed}s`;
    }, 100);

    try {
      // Race the model.test call against a 60s timeout
      const testPromise = invoke('rpc_call', {
        method: 'model.test',
        params: { modelId }
      });
      const timeoutPromise = new Promise((_, reject) =>
        setTimeout(() => reject(new Error('Test timeout (60s)')), TEST_TIMEOUT_MS)
      );
      const result = await Promise.race([testPromise, timeoutPromise]);

      clearInterval(timerInterval);
      const elapsedSec = ((Date.now() - startTime) / 1000).toFixed(1);

      let msg, className;
      if (result.success) {
        className = 'success';
        msg = `✓ ${modelId}: ${result.detail || 'OK'} (${elapsedSec}s)`;
        const u = result.usage;
        if (u && typeof u.prompt_tokens === 'number' && typeof u.completion_tokens === 'number') {
          const total = u.total_tokens ?? (u.prompt_tokens + u.completion_tokens);
          msg += ` — ${u.prompt_tokens} prompt + ${u.completion_tokens} completion = ${total} tokens`;
        }
      } else {
        className = 'error';
        msg = `✗ ${modelId}: ${result.detail || result.status || 'Failed'} (${elapsedSec}s)`;
      }
      allResults.push({ modelId, className, msg });
      resultEl.className = className;
      resultEl.textContent = msg;

      // Wait 1 second before next model (except for the last one)
      if (i < modelIds.length - 1) {
        await new Promise(resolve => setTimeout(resolve, 1000));
      }
    } catch (err) {
      clearInterval(timerInterval);
      const elapsedSec = ((Date.now() - startTime) / 1000).toFixed(1);
      const isTimeout = err && err.message && err.message.includes('Test timeout');
      const msg = isTimeout
        ? `⏱ ${modelId}: Test timed out after 60s (${elapsedSec}s)`
        : `✗ ${modelId}: ${err && err.message ? err.message : err} (${elapsedSec}s)`;
      allResults.push({ modelId, className: 'error', msg });
      resultEl.className = 'error';
      resultEl.textContent = msg;

      // Wait 1 second before next model (except for the last one)
      if (i < modelIds.length - 1) {
        await new Promise(resolve => setTimeout(resolve, 1000));
      }
    }
  }

  // Show summary if multiple models tested
  if (modelIds.length > 1) {
    const summary = allResults.map(r => r.msg).join('\n');
    resultEl.textContent = summary;
  }

  btn.disabled = false;
  btnText.textContent = 'Test Now';
  testingInProgress = false;
}

$('models-refresh').addEventListener('click', () => {
  refresh();
  loadModels();
});

/** Stop the pinned repeat and uncheck the box. */
function clearPin() {
  if (pinTimer !== null) {
    clearInterval(pinTimer);
    pinTimer = null;
  }
  $('pin-test').checked = false;
}

$('pin-test').addEventListener('change', (e) => {
  if (e.target.checked) {
    if (pinTimer !== null) {
      clearInterval(pinTimer);
    }
    pinTimer = setInterval(testSelectedModel, PIN_INTERVAL_MS);
  } else {
    clearPin();
  }
});

$('test-model').addEventListener('click', () => {
  testSelectedModel();
  // Only schedule/reset the 300s repeat if the user explicitly checked "Pin 300s".
  if ($('pin-test').checked) {
    if (pinTimer !== null) {
      clearInterval(pinTimer);
    }
    pinTimer = setInterval(testSelectedModel, PIN_INTERVAL_MS);
  }
});

let lastObservedRunning = null;
let lastObservedReloadError = null;

listen('proxy://status', (event) => {
  const nextStatus = event.payload || {};
  const nextRunning = Boolean(nextStatus.running);
  const nextReloadError = nextStatus.reloadError || '';
  const lifecycleChanged =
    lastObservedRunning === null ||
    nextRunning !== lastObservedRunning ||
    nextReloadError !== lastObservedReloadError;

  lastObservedRunning = nextRunning;
  lastObservedReloadError = nextReloadError;

  renderStatus(nextStatus);
  updateLastUpdated();

  // Only re-query models.list on start/stop/reload transitions (or if never loaded),
  // avoiding a 10-second model-list loading flicker on routine uptime ticks.
  if (lifecycleChanged || (nextRunning && modelsCache.length === 0)) {
    refresh();
    loadModels();
  }
});
listen('proxy://notification', (event) => onNotification(event.payload));
listen('proxy://export', onExport);
listen('proxy://log', (event) => appendLog(event.payload.line));

let hiddenAt = null;
let lastWakeCheckAt = 0;

function triggerWakeHealthCheck(reason, recycleIfIdle) {
  const now = Date.now();
  if (now - lastWakeCheckAt < 5000) return;
  lastWakeCheckAt = now;
  invoke('proxy_check_health', { reason, recycleIfIdle }).catch(() => {});
}

window.addEventListener('online', () => {
  triggerWakeHealthCheck('network online after sleep/disconnect', true);
});
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'hidden') {
    hiddenAt = Date.now();
  } else if (document.visibilityState === 'visible' && hiddenAt !== null) {
    const hiddenMs = Date.now() - hiddenAt;
    hiddenAt = null;
    if (hiddenMs >= 15000) {
      triggerWakeHealthCheck('window resumed after suspension', false);
    }
  }
});

// Initial load of both proxy status and configured models
refresh().then(() => loadModels());
