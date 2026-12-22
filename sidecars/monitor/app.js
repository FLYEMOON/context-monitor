/**
 * Pure offline frontend for Context, Memory & Cache Hub.
 * Zero external requests; communicates strictly with local loopback sidecar API.
 * Includes adaptive idle polling backoff, signature-guarded DOM updates, and inline memory editing.
 */
(() => {
  const POLL_ACTIVE_MS = 2400;
  const POLL_IDLE_MS = 5200;
  const POLL_DEEP_IDLE_MS = 10000;
  const CONV_REFRESH_MS = 14000;
  const RING_CIRCUMFERENCE = 2 * Math.PI * 49;

  const $ = (id) => document.getElementById(id);

  const urlParams = new URLSearchParams(window.location.search);
  const hostConvId = () => window.sidecar?.conversationId || urlParams.get('conversationId') || '';

  const state = {
    selectedConvId: hostConvId(),
    autoFollowHost: true,
    etag: '',
    snap: null,
    activeHub: 'compact',
    activeTab: 'top',
    manualTheme: null,
    lastConvFetch: 0,
    memQuery: '',
    memKind: '',
    memScope: 'workspace',
    memories: [],
    hubDirty: true,
    unchangedStreak: 0,
    pollTimer: null,
    pollInFlight: false,
    domSigs: {},
  };

  function setHtmlIfChanged(id, html) {
    const el = $(id);
    if (!el) return;
    if (state.domSigs[id] === html) return;
    state.domSigs[id] = html;
    el.innerHTML = html;
  }

  async function apiGet(path) {
    const fn = window.sidecar?.fetch
      ? window.sidecar.fetch.bind(window.sidecar)
      : window.fetch.bind(window);
    const res = await fn(path, { method: 'GET' });
    if (!res.ok) throw new Error(`${path} -> HTTP ${res.status}`);
    return res.json();
  }

  async function apiPost(path, body = {}) {
    const fn = window.sidecar?.fetch
      ? window.sidecar.fetch.bind(window.sidecar)
      : window.fetch.bind(window);
    const res = await fn(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok || data.error) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  function fmtK(tokens, digits = 1) {
    const n = Number(tokens || 0);
    if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
    if (n >= 1000) return `${(n / 1000).toFixed(digits)}K`;
    return `${Math.round(n)}`;
  }

  function fmtBytes(bytes) {
    const b = Number(bytes || 0);
    if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(2)} MB`;
    if (b >= 1024) return `${(b / 1024).toFixed(1)} KB`;
    return `${b} B`;
  }

  function fmtDuration(sec) {
    const s = Math.max(0, Number(sec || 0));
    if (s < 60) return `${s.toFixed(s < 10 ? 2 : 1)}s`;
    const m = Math.floor(s / 60);
    const rem = Math.round(s % 60);
    if (m < 60) return `${m}m ${rem}s`;
    const h = Math.floor(m / 60);
    return `${h}h ${m % 60}m`;
  }

  function fmtMs(ms) {
    const v = Math.max(0, Number(ms || 0));
    if (v >= 1000) return `${(v / 1000).toFixed(2)}s`;
    return `${Math.round(v)}ms`;
  }

  function esc(str) {
    return String(str ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function syncHostTheme() {
    if (state.manualTheme) {
      document.documentElement.dataset.theme = state.manualTheme;
      return;
    }
    const bg = getComputedStyle(document.documentElement).getPropertyValue('--background').trim();
    if (!bg) return;
    const probe = document.createElement('span');
    probe.style.cssText = 'position:absolute;visibility:hidden;color:var(--background)';
    document.body.appendChild(probe);
    const rgb = getComputedStyle(probe).color;
    probe.remove();
    const nums = (rgb.match(/[\d.]+/g) || []).map(Number);
    if (nums.length >= 3) {
      const scale = rgb.startsWith('color(') ? 1 : 255;
      const lum = (0.2126 * nums[0] + 0.7152 * nums[1] + 0.0722 * nums[2]) / scale;
      document.documentElement.dataset.theme = lum < 0.45 ? 'dark' : 'light';
    }
  }

  window.addEventListener('message', (e) => {
    if (e.data?.type === 'theme-change') {
      requestAnimationFrame(() => {
        syncHostTheme();
        state.domSigs.trajectorySvg = '';
        if (state.snap) renderTrajectoryChart(state.snap);
      });
    }
  });

  function showToast(msg) {
    const t = $('toast');
    t.textContent = msg;
    t.hidden = false;
    clearTimeout(showToast._timer);
    showToast._timer = setTimeout(() => {
      t.hidden = true;
    }, 2200);
  }

  function renderWindowCard(snap) {
    const w = snap.window;
    $('modelPill').textContent = snap.modelLabel || '未知模型';

    const badge = $('windowStatusBadge');
    badge.textContent = w.statusBadge;
    badge.className = `status-badge ${
      w.alertLevel === 'danger'
        ? 'status-danger'
        : w.alertLevel === 'warn'
          ? 'status-warn'
          : 'status-healthy'
    }`;

    const pct = Math.min(100, Math.max(0, w.usagePct));
    const dash = (pct / 100) * RING_CIRCUMFERENCE;
    const ring = $('ringProgress');
    ring.style.strokeDasharray = `${dash.toFixed(1)} ${RING_CIRCUMFERENCE.toFixed(1)}`;
    ring.style.stroke =
      w.alertLevel === 'danger'
        ? 'url(#ringGradDanger)'
        : w.alertLevel === 'warn'
          ? 'url(#ringGradWarn)'
          : 'url(#ringGradHealthy)';

    $('ringPctVal').textContent = pct.toFixed(1);
    $('ringSubText').textContent = `${fmtK(w.usedTokens, 0)} / ${fmtK(w.budgetTokens, 0)}`;

    $('usedVal').textContent = fmtK(w.usedTokens, 1);
    $('budgetVal').textContent = fmtK(w.budgetTokens, 1);
    $('remainVal').textContent = fmtK(w.remainingTokens, 1);

    const denom = Math.max(1, w.budgetTokens);
    const stackedHtml = snap.breakdown.items
      .filter((it) => it.tokens > 0)
      .map((it) => {
        const segPct = Math.max(0.4, (it.tokens / denom) * 100);
        return `<div class="stacked-seg" style="width:${segPct.toFixed(2)}%;background:${it.color}" title="${esc(it.zh)}: ${fmtK(it.tokens)}"></div>`;
      })
      .join('');
    setHtmlIfChanged('stackedBar', stackedHtml);

    $('cacheHitVal').textContent = `${w.cacheHitPct.toFixed(1)}%`;
    $('turnCountVal').textContent = String(w.turnCount);
    $('compactCountVal').textContent = String(w.compactionCount);
    $('costVal').textContent = `$${w.estimatedCostUsd.toFixed(2)}`;

    const alertEl = $('alertBanner');
    alertEl.className = `alert-banner alert-${w.alertLevel}`;
    const htmlAlert = esc(w.alertText).replace(
      /'\/compact'/g,
      `<button type="button" class="compact-chip" data-copy="/compact" title="点击复制 /compact">'/compact'</button>`
    );
    setHtmlIfChanged('alertText', htmlAlert);

    if (snap.config) {
      const splitK = Math.round((snap.config.splitTokens || 200000) / 1000);
      const fullMB = ((snap.config.splitFullBytes || 5242880) / (1024 * 1024)).toFixed(1);
      $('autoGuardChip').textContent = snap.config.autoCompactEnabled
        ? `自动守护: 开启 (≥${splitK}K / ${fullMB}MB)`
        : '自动守护: 已关闭';
    }
  }

  function renderPerfCard(snap) {
    const p = snap.performance;
    const badge = $('perfBadge');
    badge.textContent = p.badge;
    badge.className = `status-badge ${p.badge === '高延迟关注' ? 'status-warn' : 'status-perf'}`;

    const e2e = Number(p.endToEndTokPerSec || p.overallTokPerSec || 0);
    $('speedVal').textContent = p.latestTokPerSec > 0 ? p.latestTokPerSec.toFixed(1) : '—';
    $('speedSub').textContent = `中位 ${p.medianTokPerSec.toFixed(1)} · 含思考吞吐 ${e2e.toFixed(1)}`;

    $('ttftVal').textContent = p.latestTtftSec > 0 ? `${p.latestTtftSec.toFixed(2)}s` : '—';
    $('ttftSub').textContent = `中位首字 ${p.medianTtftSec.toFixed(2)}s`;

    $('thinkPctVal').textContent = `${p.thinkingSharePct.toFixed(1)}%`;
    $('thinkSub').textContent = `思考 ${fmtK(p.thinkingTokens, 1)} / 正文 ${fmtK(p.responseTokens, 1)}`;

    $('totalDurVal').textContent = fmtDuration(p.totalGenSec);
    $('latestDurSub').textContent = `最近一轮 ${p.latestTurnSec.toFixed(2)}s · ${p.latestTurnTokens} tok`;
  }

  function renderHubStats(cfg, memSummary, cacheStats, budgetTokens = 1000000) {
    const activeEl = document.activeElement;
    if (cfg) {
      const splitTok = cfg.splitTokens || 200000;
      const warnTok = cfg.warnTokens || Math.round(splitTok * 0.75);
      const pctOfBudget = Math.round((splitTok / Math.max(1, budgetTokens)) * 100);
      if (activeEl !== $('cfgAutoCompact')) $('cfgAutoCompact').checked = Boolean(cfg.autoCompactEnabled);
      if (activeEl !== $('cfgSplitTokSlider')) {
        $('cfgSplitTokSlider').value = String(splitTok);
        $('cfgSplitTokLabel').textContent = `${Math.round(splitTok / 1000)}K`;
        $('cfgWarnTokHint').textContent = `(预警 ${Math.round(warnTok / 1000)}K · 约 ${pctOfBudget}% 预算)`;
      }
      if (activeEl !== $('cfgCompactMode')) {
        $('cfgCompactMode').value = cfg.autoCompactMode || 'agent_handoff';
      }
      const mbVal = String(Math.round((cfg.splitFullBytes || 5242880) / (1024 * 1024)));
      if (activeEl !== $('cfgSplitFullMB') && [...$('cfgSplitFullMB').options].some((o) => o.value === mbVal)) {
        $('cfgSplitFullMB').value = mbVal;
      }
      const subVal = String(cfg.subagentSplitTokens || 240000);
      if (activeEl !== $('cfgSubSplitTok') && [...$('cfgSubSplitTok').options].some((o) => o.value === subVal)) {
        $('cfgSubSplitTok').value = subVal;
      }
      if (activeEl !== $('cfgBlockSubagents')) $('cfgBlockSubagents').checked = cfg.blockOnRunningSubagents !== false;
      if (activeEl !== $('cfgArchiveOld')) $('cfgArchiveOld').checked = Boolean(cfg.archiveOldOnRollover);
      if (activeEl !== $('cfgAutoExtract')) $('cfgAutoExtract').checked = Boolean(cfg.autoMemoryExtract);
      if (activeEl !== $('cfgAutoInject')) $('cfgAutoInject').checked = Boolean(cfg.autoMemoryInject);
      if (activeEl !== $('cfgCacheEnabled')) $('cfgCacheEnabled').checked = Boolean(cfg.cacheEnabled);
      $('lcStateLabel').textContent = cfg.cacheEnabled ? '已开启' : '已暂停';
    }

    if (memSummary) {
      $('hubMemTabBtn').textContent = `本地记忆库 (${memSummary.totalEntries})`;
      const hist = memSummary.recentCompactions || [];
      const histHtml = hist.length
        ? `<div class="audit-section-title">最近无损压缩续接记录</div>
           <div class="rank-list">${hist
             .slice(0, 4)
             .map((h) => {
               const savedPct =
                 h.before_tokens > 0
                   ? Math.max(0, (1 - h.after_tokens / h.before_tokens) * 100).toFixed(1)
                   : '0.0';
               const jumpBtn = h.new_conversation_id
                 ? `<button type="button" class="btn btn-soft btn-xs" data-jump-conv="${esc(h.new_conversation_id)}">打开续接会话 ↗</button>`
                 : '';
               return `
                 <div class="rank-item">
                   <div class="rank-head">
                     <span class="rank-title">${fmtK(h.before_tokens)} → ${fmtK(h.after_tokens)} (压缩 ${savedPct}%)</span>
                     ${jumpBtn}
                   </div>
                   <div class="rank-detail">原会话 ${esc(h.conversation_id.slice(0, 8))} · 模式 ${esc(h.mode)}</div>
                 </div>
               `;
             })
             .join('')}</div>`
        : '';
      setHtmlIfChanged('compactHistoryBox', histHtml);
    }

    if (cacheStats) {
      $('hubCacheTabBtn').textContent = `本地缓存 (${cacheStats.hitRatePct.toFixed(0)}%)`;
      $('lcHitRate').textContent = `${cacheStats.hitRatePct.toFixed(1)}%`;
      $('lcHitSub').textContent = `命中 ${cacheStats.totalHits} · 未命中 ${cacheStats.totalMisses}`;
      $('lcSavedMs').textContent = fmtMs(cacheStats.savedMs);
      $('lcSavedBytes').textContent = `复用 ${fmtBytes(cacheStats.savedBytes)}`;
      $('lcDiskSize').textContent = fmtBytes(cacheStats.diskBytes);
      $('lcEntriesSub').textContent = `${cacheStats.totalEntries} 项 / 上限 ${cacheStats.maxCacheMB}MB`;

      const nsNames = {
        snapshot: '会话轨迹完整快照缓存 (snapshot)',
        snapshot_prefix: '活跃会话增量前缀游标 (snapshot_prefix)',
        digest: '无损压缩结构化摘要缓存 (digest)',
        digest_prefix: '钩子与摘要增量游标 (digest_prefix)',
        sys_footprint: '系统提示词与扩展开销基线 (sys_footprint)',
        conv_list: '本地会话索引与体积缓存 (conv_list)',
      };
      const nsList = cacheStats.namespaces || [];
      const nsHtml = nsList.length
        ? nsList
            .map(
              (ns) => `
              <div class="rank-item">
                <div class="rank-head">
                  <span class="rank-title">${esc(nsNames[ns.namespace] || ns.namespace)}</span>
                  <span class="rank-tok">${fmtBytes(ns.bytes)}</span>
                </div>
                <div class="rank-detail">${ns.entries} 条缓存记录 · 累计命中 ${ns.hits} 次</div>
              </div>
            `
            )
            .join('')
        : `<div class="empty-hint">暂无持久化缓存条目，浏览会话时将自动构建</div>`;
      setHtmlIfChanged('cacheNsList', nsHtml);
    }
  }

  function renderMemoryList(memories) {
    const kindLabels = {
      checkpoint: ['压缩快照', 'kind-tool_result'],
      milestone: ['阶段沉淀', 'kind-tool_args'],
      decision: ['架构约定', 'kind-assistant'],
      preference: ['偏好规则', 'kind-user'],
      bugfix: ['排障根因', 'kind-tool_result'],
      note: ['重要笔记', 'kind-tool_args'],
    };

    if (!memories || !memories.length) {
      setHtmlIfChanged(
        'memoryListBox',
        `<div class="empty-hint">暂无匹配的本地记忆。可点击上方「🧠 提炼本会话记忆」或「+ 新增」沉淀长期经验。</div>`
      );
      return;
    }

    const listHtml = memories
      .map((m) => {
        const [kLabel, kClass] = kindLabels[m.kind] || [m.kind, 'kind-tool_args'];
        const pinStar = m.pinned ? '★ 已置顶' : '☆ 置顶';
        const scoreTag = m.hybrid_score !== undefined ? ` · 相关度 ${m.hybrid_score}` : '';
        return `
          <div class="rank-item">
            <div class="rank-head">
              <div class="rank-title-wrap">
                <span class="kind-tag ${kClass}">${esc(kLabel)}</span>
                <span class="rank-title">${esc(m.title)}</span>
              </div>
              <span class="rank-tok">≈ ${m.token_est || 0} tok</span>
            </div>
            <div class="mem-body">${esc(m.content)}</div>
            <div class="mem-actions">
              <span class="rank-detail">${esc(m.workspace_label || 'Global')} · 召回 ${m.recall_count || 0} 次${scoreTag}${m.tags ? ` · ${esc(m.tags)}` : ''}</span>
              <div class="quick-btn-group">
                <button type="button" class="btn btn-soft btn-xs" data-pin-mem="${esc(m.id)}">${pinStar}</button>
                <button type="button" class="btn btn-soft btn-xs" data-edit-mem="${esc(m.id)}">编辑</button>
                <button type="button" class="btn btn-soft btn-xs" data-copy-mem="${esc(m.id)}">复制</button>
                <button type="button" class="btn btn-danger-soft btn-xs" data-del-mem="${esc(m.id)}">删除</button>
              </div>
            </div>
          </div>
        `;
      })
      .join('');
    setHtmlIfChanged('memoryListBox', listHtml);
  }

  function resetMemForm() {
    $('memEditIdInput').value = '';
    $('memKindInput').value = 'decision';
    $('memTargetScope').value = 'current';
    $('memTitleInput').value = '';
    $('memContentInput').value = '';
    $('memTagsInput').value = '';
    $('memPinInput').checked = true;
    $('memSubmitBtn').textContent = '保存记忆';
    $('cancelEditMemBtn').hidden = true;
  }

  async function refreshHubMemories() {
    try {
      const wsKey = state.snap?.workspaceKey || '';
      const q = new URLSearchParams({
        conversationId: state.selectedConvId || '',
        workspaceKey: wsKey,
        scope: state.memScope === 'all' ? 'all' : 'workspace',
        kind: state.memKind || '',
        query: state.memQuery || '',
      });
      const data = await apiGet(`/api/hub?${q.toString()}`);
      state.memories = data.memories || [];
      renderHubStats(
        data.config,
        data.memorySummary,
        data.cacheStats,
        state.snap?.window?.budgetTokens || 1000000
      );
      renderMemoryList(state.memories);
      state.hubDirty = false;
    } catch (err) {
      console.warn('[context-monitor] refreshHubMemories failed:', err);
    }
  }

  function renderBreakdownCard(snap) {
    const bd = snap.breakdown;
    $('fixedOverheadLabel').textContent = `固定系统/扩展开销 ${fmtK(bd.fixedOverheadTokens, 1)} (${bd.fixedBudgetPct.toFixed(1)}% 预算)`;

    const bdHtml = bd.items
      .map((item) => {
        const widthPct = item.tokens > 0 ? Math.max(0.8, Math.min(100, item.pct)) : 0;
        const subHint = item.detail ? ` <span class="bd-en">· ${esc(item.detail)}</span>` : '';
        return `
          <div class="bd-row">
            <div class="bd-top">
              <div class="bd-name">
                <span class="bd-dot" style="background:${item.color}"></span>
                <span>${esc(item.zh)}</span>
                <span class="bd-en">${esc(item.en)}</span>${subHint}
              </div>
              <div class="bd-val">${fmtK(item.tokens, 1)} <span class="bd-pct">(${item.pct.toFixed(1)}%)</span></div>
            </div>
            <div class="bd-track">
              <div class="bd-fill" style="width:${widthPct.toFixed(2)}%;background:${item.color}"></div>
            </div>
          </div>
        `;
      })
      .join('');
    setHtmlIfChanged('breakdownList', bdHtml);
  }

  function renderTrajectoryChart(snap) {
    const series = snap.series || [];
    const w = snap.window;
    $('chartHeaderMeta').textContent = `峰值 ${fmtK(w.peakTokens, 1)} · 共 ${series.length} 轮`;

    const svg = $('trajectorySvg');
    const tooltip = $('chartTooltip');
    tooltip.hidden = true;

    const chartSig = `${document.documentElement.dataset.theme}|${w.budgetTokens}|${w.peakTokens}|${series.length}|${series[series.length - 1]?.totalContext || 0}`;
    if (state.domSigs.trajectorySvg === chartSig) return;
    state.domSigs.trajectorySvg = chartSig;

    if (!series.length) {
      svg.innerHTML = `<text x="320" y="108" text-anchor="middle" fill="var(--text-muted)" font-size="12">暂无模型调用轨迹数据</text>`;
      return;
    }

    const W = 640;
    const H = 210;
    const padL = 52;
    const padR = 16;
    const padT = 14;
    const padB = 26;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;

    const maxVal = Math.max(w.budgetTokens * 1.08, w.peakTokens * 1.08, 60000);
    const xOf = (idx) =>
      series.length === 1 ? padL + plotW / 2 : padL + (idx / (series.length - 1)) * plotW;
    const yOf = (val) => padT + plotH - Math.min(1, Math.max(0, val / maxVal)) * plotH;

    const yTicks = [0, maxVal / 3, (maxVal * 2) / 3, maxVal];
    const gridSvg = yTicks
      .map((tv) => {
        const y = yOf(tv).toFixed(1);
        return `
          <line x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}" stroke="var(--border-subtle)" stroke-width="1" />
          <text x="${padL - 8}" y="${Number(y) + 3.5}" text-anchor="end" fill="var(--text-muted)" font-size="10" font-family="var(--font-mono)">${tv === 0 ? '0' : fmtK(tv, 1)}</text>
        `;
      })
      .join('');

    const budgetY = yOf(w.budgetTokens).toFixed(1);
    const budgetLine = `<line x1="${padL}" y1="${budgetY}" x2="${W - padR}" y2="${budgetY}" stroke="#F43F5E" stroke-opacity="0.65" stroke-width="1.2" stroke-dasharray="4 4" />`;

    const totalPts = series.map((pt, i) => [xOf(i), yOf(pt.totalContext)]);
    const cachePts = series.map((pt, i) => [xOf(i), yOf(pt.cacheRead)]);
    const baseY = yOf(0);

    const linePath = (pts) =>
      pts.map((p, i) => `${i === 0 ? 'M' : 'L'}${p[0].toFixed(1)},${p[1].toFixed(1)}`).join(' ');
    const areaPath = (pts) =>
      `${linePath(pts)} L${pts[pts.length - 1][0].toFixed(1)},${baseY.toFixed(1)} L${pts[0][0].toFixed(1)},${baseY.toFixed(1)} Z`;

    const xStep = Math.max(1, Math.ceil((series.length - 1) / 5));
    const xLabels = [];
    for (let i = 0; i < series.length; i += xStep) {
      xLabels.push(
        `<text x="${xOf(i).toFixed(1)}" y="${H - 6}" text-anchor="middle" fill="var(--text-muted)" font-size="10" font-family="var(--font-mono)">#${series[i].turn}</text>`
      );
    }

    const compactMarkers = series
      .map((pt, i) => {
        if (!pt.compacted) return '';
        const cx = xOf(i).toFixed(1);
        const cy = yOf(pt.totalContext).toFixed(1);
        return `
          <line x1="${cx}" y1="${padT}" x2="${cx}" y2="${baseY.toFixed(1)}" stroke="#F59E0B" stroke-width="1.2" stroke-dasharray="3 3" />
          <circle cx="${cx}" cy="${cy}" r="4.5" fill="#F59E0B" stroke="var(--bg-card)" stroke-width="1.5" />
        `;
      })
      .join('');

    const lastPt = totalPts[totalPts.length - 1];

    svg.innerHTML = `
      <defs>
        <linearGradient id="totalAreaGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#6366F1" stop-opacity="0.28" />
          <stop offset="100%" stop-color="#6366F1" stop-opacity="0.02" />
        </linearGradient>
        <linearGradient id="cacheAreaGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#22D3EE" stop-opacity="0.22" />
          <stop offset="100%" stop-color="#22D3EE" stop-opacity="0.02" />
        </linearGradient>
      </defs>
      ${gridSvg}
      ${budgetLine}
      <path d="${areaPath(totalPts)}" fill="url(#totalAreaGrad)" />
      <path d="${areaPath(cachePts)}" fill="url(#cacheAreaGrad)" />
      <path d="${linePath(cachePts)}" fill="none" stroke="#22D3EE" stroke-width="1.7" stroke-linejoin="round" />
      <path d="${linePath(totalPts)}" fill="none" stroke="#6366F1" stroke-width="2.1" stroke-linejoin="round" />
      ${compactMarkers}
      <circle cx="${lastPt[0].toFixed(1)}" cy="${lastPt[1].toFixed(1)}" r="4" fill="#6366F1" stroke="var(--bg-card)" stroke-width="1.8" />
      <line id="hoverGuide" x1="0" y1="${padT}" x2="0" y2="${baseY.toFixed(1)}" stroke="var(--text-muted)" stroke-width="1" stroke-dasharray="2 2" visibility="hidden" />
      ${xLabels.join('')}
    `;

    const container = $('chartContainer');
    container.onmousemove = (ev) => {
      const rect = svg.getBoundingClientRect();
      if (!rect.width) return;
      const relX = ((ev.clientX - rect.left) / rect.width) * W;
      const clamped = Math.max(padL, Math.min(W - padR, relX));
      const idx =
        series.length === 1
          ? 0
          : Math.round(((clamped - padL) / plotW) * (series.length - 1));
      const pt = series[Math.max(0, Math.min(series.length - 1, idx))];
      if (!pt) return;

      const gx = xOf(idx);
      const guide = document.getElementById('hoverGuide');
      if (guide) {
        guide.setAttribute('x1', gx.toFixed(1));
        guide.setAttribute('x2', gx.toFixed(1));
        guide.setAttribute('visibility', 'visible');
      }

      const hitRate = pt.promptTokens > 0 ? ((pt.cacheRead / pt.promptTokens) * 100).toFixed(1) : '0.0';
      const burstNote = pt.bufferedBurst ? ' (单块瞬时返回，按全轮折算)' : '';
      tooltip.innerHTML = `
        <div><b>#${pt.turn}</b> · ${esc(pt.modelLabel)}${pt.compacted ? ' <span style="color:#f59e0b">[压缩节点]</span>' : ''}</div>
        <div>总上下文: <b>${fmtK(pt.totalContext, 1)}</b> · 缓存: <b>${fmtK(pt.cacheRead, 1)}</b> (${hitRate}%)</div>
        <div>输出: ${pt.outputTokens} tok (思考 ${pt.thinkingTokens}) · TTFT ${pt.ttftSec}s · ${pt.tokPerSec} tok/s${burstNote}</div>
      `;
      tooltip.hidden = false;
      const leftPx = Math.min(
        Math.max(8, ev.clientX - rect.left - 90),
        Math.max(8, rect.width - 250)
      );
      tooltip.style.left = `${leftPx}px`;
    };

    container.onmouseleave = () => {
      tooltip.hidden = true;
      const guide = document.getElementById('hoverGuide');
      if (guide) guide.setAttribute('visibility', 'hidden');
    };
  }

  function renderAuditTabs(snap) {
    const top = snap.topConsumers || [];
    const maxTopTok = Math.max(1, top[0]?.tokens || 1);
    const topHtml = top.length
      ? `<div class="rank-list">${top
          .map((it) => {
            const wPct = Math.max(2, (it.tokens / maxTopTok) * 100);
            return `
              <div class="rank-item">
                <div class="rank-head">
                  <div class="rank-title-wrap">
                    <span class="kind-tag kind-${esc(it.kind)}">${esc(it.badge)}</span>
                    <span class="rank-title">#${it.rank} ${esc(it.title)}</span>
                  </div>
                  <span class="rank-tok">≈ ${fmtK(it.tokens, 1)}</span>
                </div>
                <div class="rank-detail">Step #${it.stepIndex} · ${esc(it.detail)}</div>
                <div class="rank-bar"><div class="rank-bar-fill" style="width:${wPct.toFixed(1)}%"></div></div>
              </div>
            `;
          })
          .join('')}</div>`
      : `<div class="empty-hint">当前会话暂无可统计的大额消耗步骤</div>`;
    setHtmlIfChanged('tabPanelTop', topHtml);

    const tools = snap.toolStats || [];
    const toolsHtml = tools.length
      ? `<div class="rank-list">${tools
          .map((t, i) => {
            const errBadge = t.errors > 0 ? ` · <span style="color:#e11d48">${t.errors} 失败</span>` : '';
            return `
              <div class="rank-item">
                <div class="rank-head">
                  <div class="rank-title-wrap">
                    <span class="kind-tag kind-tool_args">${t.calls} 次</span>
                    <span class="rank-title">#${i + 1} ${esc(t.name)}</span>
                  </div>
                  <span class="rank-tok">≈ ${fmtK(t.totalTokens, 1)} (${t.sharePct.toFixed(1)}%)</span>
                </div>
                <div class="rank-detail">调用参数 ${fmtK(t.argTokens, 1)} · 返回载荷 ${fmtK(t.resultTokens, 1)}${errBadge}</div>
                <div class="rank-bar"><div class="rank-bar-fill" style="width:${Math.max(2, t.sharePct).toFixed(1)}%"></div></div>
              </div>
            `;
          })
          .join('')}</div>`
      : `<div class="empty-hint">当前会话暂未执行任何工具调用</div>`;
    setHtmlIfChanged('tabPanelTools', toolsHtml);

    const a = snap.audit;
    const compactRows = (snap.compactions || []).length
      ? snap.compactions
          .map(
            (c, i) =>
              `<span class="plugin-chip">#${i + 1} 第 ${c.turn} 轮: ${fmtK(c.fromTokens)} → ${fmtK(c.toTokens)} (释放 ${fmtK(c.savedTokens)})</span>`
          )
          .join('')
      : `<span class="plugin-chip">尚未触发原生 /compact 压缩</span>`;

    const pluginChips = (a.enabledPlugins || [])
      .map((p) => `<span class="plugin-chip">${esc(p.displayName)} (${esc(p.dir)})</span>`)
      .join('');

    const ruleChips = (a.rulesFiles || []).length
      ? a.rulesFiles
          .map((r) => `<span class="plugin-chip">${esc(r.name)} ≈ ${fmtK(r.tokens, 1)}</span>`)
          .join('')
      : `<span class="plugin-chip">无常驻规则文件</span>`;

    const auditHtml = `
      <div class="audit-grid">
        <div class="audit-kv">
          <div class="audit-k">Conversation ID</div>
          <div class="audit-v">${esc(snap.conversationId)}</div>
        </div>
        <div class="audit-kv">
          <div class="audit-k">Trajectory ID</div>
          <div class="audit-v">${esc(snap.trajectoryId || '—')}</div>
        </div>
        <div class="audit-kv">
          <div class="audit-k">本地 SQLite 轨迹库 (DB + WAL)</div>
          <div class="audit-v">${fmtBytes(a.dbBytes)} + ${fmtBytes(a.walBytes)}</div>
        </div>
        <div class="audit-kv">
          <div class="audit-k">本地 JSONL 日志 (Compact / Full)</div>
          <div class="audit-v">${fmtBytes(a.transcriptBytes)} / ${fmtBytes(a.fullTranscriptBytes)}</div>
        </div>
        <div class="audit-kv">
          <div class="audit-k">累计未命中输入 / 缓存读取</div>
          <div class="audit-v">${fmtK(a.totals.uncachedInput)} / ${fmtK(a.totals.cacheRead)} (${snap.window.cumulativeCacheHitPct.toFixed(1)}%)</div>
        </div>
        <div class="audit-kv">
          <div class="audit-k">已挂载组件统计</div>
          <div class="audit-v">内置工具 ${a.builtinToolsCount} · 技能 ${a.loadedSkillsCount} · MCP(${a.mcpEagerCount} Eager / ${a.mcpLazyCount} Lazy)</div>
        </div>
      </div>

      <div class="audit-section-title">原生压缩节点记录</div>
      <div class="chip-wrap">${compactRows}</div>

      <div class="audit-section-title">当前启用插件 (${(a.enabledPlugins || []).length})</div>
      <div class="chip-wrap">${pluginChips}</div>

      <div class="audit-section-title">常驻规则文件明细</div>
      <div class="chip-wrap">${ruleChips}</div>
    `;
    setHtmlIfChanged('tabPanelAudit', auditHtml);
  }

  function renderAll(snap) {
    renderWindowCard(snap);
    renderPerfCard(snap);
    renderHubStats(snap.config, snap.memorySummary, snap.cacheStats, snap.window?.budgetTokens);
    renderBreakdownCard(snap);
    renderTrajectoryChart(snap);
    renderAuditTabs(snap);
  }

  async function saveConfigPatch(patch) {
    try {
      const res = await apiPost('/api/config', patch);
      if (state.snap) {
        state.snap.config = res.config;
        renderWindowCard(state.snap);
        renderHubStats(
          res.config,
          state.snap.memorySummary,
          state.snap.cacheStats,
          state.snap.window?.budgetTokens
        );
      }
      showToast('本地配置已保存生效');
    } catch (err) {
      showToast(`保存失败: ${err.message}`);
    }
  }

  async function runCompactedRollover(btnEl) {
    if (!state.selectedConvId) return;
    const origTxt = btnEl.textContent;
    btnEl.disabled = true;
    btnEl.textContent = '⏳ 正在提炼并创建压缩会话…';
    try {
      const res = await apiPost('/api/compact/execute', {
        conversationId: state.selectedConvId,
        autoStart: true,
      });
      const box = $('rolloverResultBox');
      box.hidden = false;
      box.innerHTML = `
        <span>✅ 已无损压缩 <b>${fmtK(res.beforeTokens)} → ${fmtK(res.afterTokens)}</b> (节省 ${res.compressionRatioPct}%) 并归档本地记忆</span>
        <button type="button" class="btn btn-primary btn-xs" data-jump-conv="${esc(res.newConversationId)}">立即跳转新会话 ↗</button>
      `;
      showToast(`已创建压缩延续会话 (${res.compressionRatioPct}% 压缩率)`);
      state.hubDirty = true;
      await refreshHubMemories();
      if (window.sidecar?.ui?.toggleConversation) {
        window.sidecar.ui.toggleConversation(res.newConversationId);
      }
    } catch (err) {
      showToast(`压缩续接失败: ${err.message}`);
    } finally {
      btnEl.disabled = false;
      btnEl.textContent = origTxt;
    }
  }

  async function refreshConversationsList() {
    const now = Date.now();
    const minInterval = state.unchangedStreak >= 6 ? CONV_REFRESH_MS * 2 : CONV_REFRESH_MS;
    if (now - state.lastConvFetch < minInterval) return;
    try {
      const reqHostId = hostConvId();
      const q = new URLSearchParams({ limit: '35' });
      if (reqHostId) q.set('conversationId', reqHostId);
      const data = await apiGet(`/api/conversations?${q.toString()}`);
      state.lastConvFetch = Date.now();

      const select = $('convSelect');
      // Never rebuild <select> options while user has the dropdown focused/open
      if (document.activeElement === select) return;

      const hostId = reqHostId || data.activeConversationId || '';
      const list = Array.isArray(data.conversations) ? [...data.conversations] : [];

      if (hostId && !list.some((c) => c.conversationId === hostId)) {
        list.unshift({
          conversationId: hostId,
          title: `当前新会话 (${hostId.slice(0, 8)})`,
          isSubagent: false,
          dbBytes: 0,
        });
      }

      if (state.autoFollowHost && hostId && state.selectedConvId !== hostId) {
        state.selectedConvId = hostId;
        state.etag = '';
        state.hubDirty = true;
      }
      if (!state.selectedConvId && list.length > 0) {
        state.selectedConvId = hostId || list[0].conversationId;
      }

      if (list.length === 0) {
        setHtmlIfChanged('convSelect', `<option value="">暂无本地会话记录</option>`);
        return;
      }

      const optsHtml = list
        .map((c) => {
          const isHost = hostId && c.conversationId === hostId;
          const prefix = isHost ? '● [当前] ' : c.isSubagent ? '↳ [子代理] ' : '';
          const sizeTag = c.dbBytes > 0 ? ` (${fmtBytes(c.dbBytes)})` : '';
          const sel = c.conversationId === state.selectedConvId ? 'selected' : '';
          return `<option value="${esc(c.conversationId)}" ${sel}>${esc(prefix + c.title + sizeTag)}</option>`;
        })
        .join('');
      setHtmlIfChanged('convSelect', optsHtml);
    } catch (err) {
      state.lastConvFetch = 0;
      console.warn('[context-monitor] list conversations failed:', err);
    }
  }

  function scheduleNextPoll(delayOverrideMs = null) {
    clearTimeout(state.pollTimer);
    if (document.hidden) return;
    const delay =
      delayOverrideMs !== null
        ? delayOverrideMs
        : state.unchangedStreak >= 18
          ? POLL_DEEP_IDLE_MS
          : state.unchangedStreak >= 5
            ? POLL_IDLE_MS
            : POLL_ACTIVE_MS;
    state.pollTimer = setTimeout(() => pollSnapshot(false), delay);
  }

  async function pollSnapshot(force = false) {
    if (state.pollInFlight && !force) return;
    state.pollInFlight = true;
    try {
      if (force) state.unchangedStreak = 0;
      await refreshConversationsList();
      const q = new URLSearchParams();
      if (state.selectedConvId) q.set('conversationId', state.selectedConvId);
      if (!force && state.etag) q.set('etag', state.etag);

      const res = await apiGet(`/api/snapshot?${q.toString()}`);
      $('liveDot').style.background = '#10b981';

      if (res.unchanged) {
        state.unchangedStreak++;
        if (res.cacheStats || res.memorySummary) {
          renderHubStats(
            res.config,
            res.memorySummary,
            res.cacheStats,
            state.snap?.window?.budgetTokens || 1000000
          );
        }
        if (state.hubDirty && state.activeHub === 'memory') {
          await refreshHubMemories();
        }
        return;
      }
      if (!res.found) {
        state.unchangedStreak++;
        $('alertBanner').className = 'alert-banner alert-healthy';
        $('alertText').textContent =
          res.error || '当前会话尚未生成本地轨迹，发送首条消息后将自动刷新';
        return;
      }

      state.unchangedStreak = 0;
      state.etag = res.etag || '';
      state.snap = res;
      if (!state.selectedConvId && res.conversationId) {
        state.selectedConvId = res.conversationId;
      }
      renderAll(res);
      if (state.hubDirty || state.activeHub === 'memory') {
        await refreshHubMemories();
      }
    } catch (err) {
      state.unchangedStreak++;
      $('liveDot').style.background = '#f59e0b';
      if (!state.snap) {
        $('alertBanner').className = 'alert-banner alert-warn';
        $('alertText').textContent = `本地监控服务连接重试中：${err.message}`;
        const select = $('convSelect');
        if (select && select.options.length === 1 && !select.options[0].value) {
          select.options[0].textContent = '等待本地监控服务响应…';
        }
      }
      console.warn('[context-monitor] snapshot poll failed:', err);
    } finally {
      state.pollInFlight = false;
      scheduleNextPoll();
    }
  }

  // Event bindings
  $('convSelect').addEventListener('change', (e) => {
    state.selectedConvId = e.target.value;
    state.autoFollowHost = state.selectedConvId === hostConvId();
    state.etag = '';
    state.hubDirty = true;
    $('rolloverResultBox').hidden = true;
    $('capsulePreviewBox').hidden = true;
    pollSnapshot(true);
  });

  $('refreshBtn').addEventListener('click', () => {
    state.lastConvFetch = 0;
    state.hubDirty = true;
    pollSnapshot(true);
  });

  $('themeBtn').addEventListener('click', () => {
    const cur = document.documentElement.dataset.theme || 'light';
    state.manualTheme = cur === 'dark' ? 'light' : 'dark';
    document.documentElement.dataset.theme = state.manualTheme;
    state.domSigs.trajectorySvg = '';
    if (state.snap) renderTrajectoryChart(state.snap);
  });

  // Hub tabs
  document.querySelectorAll('.hub-tab').forEach((btn) => {
    btn.addEventListener('click', () => {
      document.querySelectorAll('.hub-tab').forEach((b) => b.classList.remove('active'));
      btn.classList.add('active');
      state.activeHub = btn.dataset.hub;
      $('hubPanelCompact').hidden = state.activeHub !== 'compact';
      $('hubPanelMemory').hidden = state.activeHub !== 'memory';
      $('hubPanelCache').hidden = state.activeHub !== 'cache';
      if (state.activeHub === 'memory') refreshHubMemories();
    });
  });

  // Audit tabs
  document.querySelectorAll('.audit-tab').forEach((btn) => {
    btn.addEventListener('click', () => {
      document.querySelectorAll('.audit-tab').forEach((b) => b.classList.remove('active'));
      btn.classList.add('active');
      state.activeTab = btn.dataset.tab;
      $('tabPanelTop').hidden = state.activeTab !== 'top';
      $('tabPanelTools').hidden = state.activeTab !== 'tools';
      $('tabPanelAudit').hidden = state.activeTab !== 'audit';
    });
  });

  // Config controls
  $('cfgAutoCompact').addEventListener('change', (e) =>
    saveConfigPatch({ autoCompactEnabled: e.target.checked })
  );
  $('cfgSplitTokSlider').addEventListener('input', (e) => {
    const splitTok = Number(e.target.value);
    const warnTok = Math.round(splitTok * 0.75);
    const budget = state.snap?.window?.budgetTokens || 1000000;
    const pct = Math.round((splitTok / Math.max(1, budget)) * 100);
    $('cfgSplitTokLabel').textContent = `${Math.round(splitTok / 1000)}K`;
    $('cfgWarnTokHint').textContent = `(预警 ${Math.round(warnTok / 1000)}K · 约 ${pct}% 预算)`;
  });
  $('cfgSplitTokSlider').addEventListener('change', (e) =>
    saveConfigPatch({ splitTokens: Number(e.target.value) })
  );
  $('cfgCompactMode').addEventListener('change', (e) =>
    saveConfigPatch({ autoCompactMode: e.target.value })
  );
  $('cfgSplitFullMB').addEventListener('change', (e) =>
    saveConfigPatch({ splitFullMB: Number(e.target.value) })
  );
  $('cfgSubSplitTok').addEventListener('change', (e) =>
    saveConfigPatch({ subagentSplitTokens: Number(e.target.value) })
  );
  $('cfgBlockSubagents').addEventListener('change', (e) =>
    saveConfigPatch({ blockOnRunningSubagents: e.target.checked })
  );
  $('cfgArchiveOld').addEventListener('change', (e) =>
    saveConfigPatch({ archiveOldOnRollover: e.target.checked })
  );
  $('cfgAutoExtract').addEventListener('change', (e) =>
    saveConfigPatch({ autoMemoryExtract: e.target.checked })
  );
  $('cfgAutoInject').addEventListener('change', (e) =>
    saveConfigPatch({ autoMemoryInject: e.target.checked })
  );
  $('cfgCacheEnabled').addEventListener('change', (e) =>
    saveConfigPatch({ cacheEnabled: e.target.checked })
  );

  // Quick & Hub Compaction actions
  $('quickExtractBtn').addEventListener('click', async () => {
    try {
      const res = await apiPost('/api/memory/extract', {
        conversationId: state.selectedConvId,
      });
      showToast(`已提炼并归并至记忆库: ${res.memory.title.slice(0, 22)}`);
      state.hubDirty = true;
      await refreshHubMemories();
    } catch (err) {
      showToast(`提炼失败: ${err.message}`);
    }
  });

  $('quickCompactBtn').addEventListener('click', (e) => runCompactedRollover(e.currentTarget));
  $('execCapsuleBtn').addEventListener('click', (e) => runCompactedRollover(e.currentTarget));

  $('previewCapsuleBtn').addEventListener('click', async () => {
    try {
      const res = await apiPost('/api/compact/preview', {
        conversationId: state.selectedConvId,
      });
      const box = $('capsulePreviewBox');
      box.hidden = false;
      box.innerHTML = `
        <div class="rank-head">
          <span class="rank-title">📦 压缩预览：${fmtK(res.beforeTokens)} → ${fmtK(res.afterTokens)} (节省 ${res.compressionRatioPct}%)</span>
          <button type="button" class="btn btn-soft btn-xs" data-copy-raw="${esc(res.markdown)}">复制胶囊全文</button>
        </div>
        <pre class="capsule-pre">${esc(res.markdown)}</pre>
      `;
    } catch (err) {
      showToast(`预览失败: ${err.message}`);
    }
  });

  // Memory Search, Filters, Prune & Inline Edit Form
  let searchTimer = null;
  $('memSearchInput').addEventListener('input', (e) => {
    state.memQuery = e.target.value;
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => refreshHubMemories(), 200);
  });

  $('memKindFilter').addEventListener('change', (e) => {
    state.memKind = e.target.value;
    refreshHubMemories();
  });

  $('memScopeSelect').addEventListener('change', (e) => {
    state.memScope = e.target.value;
    refreshHubMemories();
  });

  $('pruneMemBtn').addEventListener('click', async () => {
    try {
      const res = await apiPost('/api/memory/prune', {
        workspaceKey: state.snap?.workspaceKey || '',
      });
      showToast(`已清理 ${res.pruned} 条陈旧零召回自动快照`);
      await refreshHubMemories();
    } catch (err) {
      showToast(`清理失败: ${err.message}`);
    }
  });

  $('toggleNewMemBtn').addEventListener('click', () => {
    const form = $('newMemForm');
    if (!form.hidden && !$('memEditIdInput').value) {
      form.hidden = true;
      return;
    }
    resetMemForm();
    form.hidden = false;
    $('memTitleInput').focus();
  });

  $('cancelEditMemBtn').addEventListener('click', () => {
    resetMemForm();
    $('newMemForm').hidden = true;
  });

  $('newMemForm').addEventListener('submit', async (e) => {
    e.preventDefault();
    const editId = $('memEditIdInput').value.trim();
    const targetScope = $('memTargetScope').value;
    const wsKey =
      targetScope === 'global' ? 'global' : state.snap?.workspaceKey || 'global';
    try {
      await apiPost('/api/memory/save', {
        id: editId,
        workspaceKey: wsKey,
        kind: $('memKindInput').value,
        title: $('memTitleInput').value,
        content: $('memContentInput').value,
        tags: $('memTagsInput').value,
        pinned: $('memPinInput').checked,
        sourceConvId: state.selectedConvId || '',
      });
      resetMemForm();
      $('newMemForm').hidden = true;
      showToast(editId ? '记忆条目修改已保存' : '已保存至本地 SQLite FTS5 记忆库');
      await refreshHubMemories();
    } catch (err) {
      showToast(`保存失败: ${err.message}`);
    }
  });

  // Cache buttons
  $('pruneCacheBtn').addEventListener('click', async () => {
    try {
      const res = await apiPost('/api/cache/clear', { mode: 'expired' });
      renderHubStats(null, null, res.cacheStats);
      showToast(`已清理 ${res.cleared} 条过期/超限缓存`);
    } catch (err) {
      showToast(`清理失败: ${err.message}`);
    }
  });

  $('clearCacheBtn').addEventListener('click', async () => {
    try {
      const res = await apiPost('/api/cache/clear', { mode: 'reset_all' });
      state.etag = '';
      renderHubStats(null, null, res.cacheStats);
      showToast(`已清空并重建 ${res.cleared} 条本地缓存记录`);
      pollSnapshot(true);
    } catch (err) {
      showToast(`清空失败: ${err.message}`);
    }
  });

  // Delegated click handlers (copy, pin/edit/delete memory, jump conversation)
  document.addEventListener('click', async (e) => {
    const copyBtn = e.target.closest('[data-copy]');
    if (copyBtn) {
      const text = copyBtn.getAttribute('data-copy');
      navigator.clipboard?.writeText(text).then(
        () => showToast(`已复制 '${text}'，粘贴至输入框即可执行`),
        () => showToast(`请在输入框输入 ${text}`)
      );
      return;
    }

    const copyRaw = e.target.closest('[data-copy-raw]');
    if (copyRaw) {
      const text = copyRaw.getAttribute('data-copy-raw');
      navigator.clipboard?.writeText(text).then(() => showToast('已复制压缩胶囊全文'));
      return;
    }

    const jumpBtn = e.target.closest('[data-jump-conv]');
    if (jumpBtn) {
      const targetId = jumpBtn.getAttribute('data-jump-conv');
      if (window.sidecar?.ui?.toggleConversation) {
        window.sidecar.ui.toggleConversation(targetId);
      } else {
        state.selectedConvId = targetId;
        state.etag = '';
        pollSnapshot(true);
      }
      return;
    }

    const pinBtn = e.target.closest('[data-pin-mem]');
    if (pinBtn) {
      const id = pinBtn.getAttribute('data-pin-mem');
      await apiPost('/api/memory/pin', { id });
      await refreshHubMemories();
      return;
    }

    const editBtn = e.target.closest('[data-edit-mem]');
    if (editBtn) {
      const id = editBtn.getAttribute('data-edit-mem');
      const found = state.memories.find((m) => m.id === id);
      if (found) {
        $('memEditIdInput').value = found.id;
        $('memKindInput').value = found.kind || 'note';
        $('memTargetScope').value = found.workspace_key === 'global' ? 'global' : 'current';
        $('memTitleInput').value = found.title || '';
        $('memContentInput').value = found.content || '';
        $('memTagsInput').value = found.tags || '';
        $('memPinInput').checked = Boolean(found.pinned);
        $('memSubmitBtn').textContent = '保存修改';
        $('cancelEditMemBtn').hidden = false;
        $('newMemForm').hidden = false;
        $('memTitleInput').focus();
      }
      return;
    }

    const copyMemBtn = e.target.closest('[data-copy-mem]');
    if (copyMemBtn) {
      const id = copyMemBtn.getAttribute('data-copy-mem');
      const found = state.memories.find((m) => m.id === id);
      if (found) {
        navigator.clipboard?.writeText(`【${found.title}】\n${found.content}`);
        showToast('已复制记忆条目内容');
      }
      return;
    }

    const delBtn = e.target.closest('[data-del-mem]');
    if (delBtn) {
      const id = delBtn.getAttribute('data-del-mem');
      await apiPost('/api/memory/delete', { id });
      if ($('memEditIdInput').value === id) {
        resetMemForm();
        $('newMemForm').hidden = true;
      }
      showToast('已删除记忆条目');
      await refreshHubMemories();
    }
  });

  // Boot
  syncHostTheme();
  pollSnapshot(true);
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      clearTimeout(state.pollTimer);
    } else {
      state.unchangedStreak = 0;
      pollSnapshot(false);
    }
  });
})();
