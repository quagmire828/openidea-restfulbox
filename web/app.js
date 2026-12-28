(() => {
  const RB = window.__RB;
  const {
    state,
    el,
    post,
    persistState,
    showToast,
    esc,
    escAttr,
    escapeReg,
    countEnabledKeyed,
    copyTextToClipboard,
    addAndFocusRow,
    applyDateFormatToJson,
    openSource,
    COMMON_HEADER_NAMES,
    attachAutocomplete,
  } = RB;

  function selectEndpoint(ep, revealInTree = false) {
    state.selectedEndpointId = ep.id;
    state.expandedModules.add(ep.module);
    state.expandedControllers.add(RB.controllerGroupKey(ep));

    if (revealInTree) {
      const visible = RB.filteredEndpoints();
      if (!visible.some((x) => x.id === ep.id)) {
        state.searchText = "";
        el("search-input").value = "";
        el("btn-clear-search").classList.add("hidden");
        state.methodFilter = "ALL";
        el("method-filter").value = "ALL";
      }
    }

    el("req-method").value = ep.httpMethod || "GET";
    let resolvedPath = ep.path || "/";
    for (const pp of ep.pathParams || []) {
      const val = pp.value || "1";
      resolvedPath = resolvedPath.replace(new RegExp(`\\{${escapeReg(pp.key)}\\}`, "g"), encodeURIComponent(val));
    }

    state.params = (ep.queryParams || []).map((p) => ({ ...p }));
    const base = RB.currentBaseUrl(ep);
    el("req-url").value = buildUrlWithParams(base + resolvedPath, state.params);

    const hdrs = [];
    if (ep.contentType) {
      hdrs.push({ key: "Content-Type", value: ep.contentType, enabled: true });
    }
    for (const h of ep.headers || []) hdrs.push({ ...h });
    state.headers = hdrs;

    if (ep.bodyJson) {
      state.bodyType = "json";
      state.bodyText = applyDateFormatToJson(ep.bodyJson);
    } else if (["POST", "PUT", "PATCH"].includes(ep.httpMethod)) {
      state.bodyType = "json";
      state.bodyText = "{}";
    } else {
      state.bodyType = "none";
      state.bodyText = "";
    }
    el("body-type").value = state.bodyType;
    el("req-body").value = state.bodyText;

    el("selected-ep-hint").textContent = `${ep.controller}#${ep.methodName}`;
    renderKvList("headers-list", state.headers, "headers");
    renderKvList("params-list", state.params, "params");
    renderInfoTab(ep);
    if (revealInTree) {
      RB.renderTree();
      RB.scrollToEndpointRow(ep.id);
    } else {
      RB.updateTreeSelection(ep.id);
    }
  }

  function renderInfoTab(ep) {
    if (!ep) {
      el("info-content").textContent = "在上方接口树中选择一个接口查看详情。";
      return;
    }
    el("info-content").innerHTML = `
      <div class="rb-info-row"><span class="rb-info-k">模块：</span><b>${esc(ep.module)}</b></div>
      <div class="rb-info-row"><span class="rb-info-k">控制器：</span>${esc(ep.controller)} ${ep.controllerSummary ? `(${esc(ep.controllerSummary)})` : ""}</div>
      <div class="rb-info-row"><span class="rb-info-k">方法名：</span><code>${esc(ep.methodName)}</code></div>
      <div class="rb-info-row"><span class="rb-info-k">框架：</span>${esc(ep.framework)}</div>
      <div class="rb-info-row"><span class="rb-info-k">注释说明：</span>${esc(ep.summary || "无")}</div>
      <div class="rb-info-row"><span class="rb-info-k">源码位置：</span><button id="btn-info-jump" class="rb-btn-link">${esc(ep.relPath)}:${ep.line + 1}</button></div>
    `;
    const btn = document.getElementById("btn-info-jump");
    if (btn) btn.addEventListener("click", () => openSource(ep));
  }

  function renderKvList(containerId, items, kind) {
    const box = el(containerId);
    if (!box) return;
    box.innerHTML = "";
    const isHeader = kind === "headers" || kind === "globalHeaders";
    const onBadge = kind === "globalHeaders" ? RB.updateGlobalHeadersBadge : updateBadges;
    (items || []).forEach((item, idx) => {
      const row = document.createElement("div");
      row.className = "rb-kv-row";
      row.innerHTML = `
        <input type="checkbox" ${item.enabled !== false ? "checked" : ""} />
        <input type="text" placeholder="${isHeader ? "添加参数" : "key"}" value="${escAttr(item.key || "")}" />
        <input type="text" placeholder="${kind === "globalHeaders" ? "Header Value" : "value"}" value="${escAttr(item.value || "")}" />
        <button class="rb-icon-btn" title="删除">×</button>
      `;
      const [chk, kIn, vIn, del] = row.children;
      chk.addEventListener("change", () => {
        item.enabled = chk.checked;
        if (kind === "params") syncUrlFromParams();
        onBadge();
      });
      kIn.addEventListener("input", () => {
        item.key = kIn.value;
        if (kind === "params") syncUrlFromParams();
        if (isHeader) onBadge();
      });
      vIn.addEventListener("input", () => {
        item.value = vIn.value;
        if (kind === "params") syncUrlFromParams();
      });
      if (isHeader) {
        attachAutocomplete(kIn, () => COMMON_HEADER_NAMES, (chosen) => {
          kIn.value = chosen;
          item.key = chosen;
          onBadge();
          vIn.focus();
        });
        attachAutocomplete(vIn, () => RB.headerValueCandidates(kIn.value), (chosen) => {
          vIn.value = chosen;
          item.value = chosen;
        });
      }
      del.addEventListener("click", () => {
        items.splice(idx, 1);
        renderKvList(containerId, items, kind);
        if (kind === "params") syncUrlFromParams();
      });
      box.appendChild(row);
    });
    onBadge();
  }

  function updateBadges() {
    el("badge-headers").textContent = String(countEnabledKeyed(state.headers));
    el("badge-params").textContent = String(countEnabledKeyed(state.params));
  }

  function buildUrlWithParams(baseUrl, params) {
    const baseOnly = (baseUrl || "").split("?")[0];
    const qs = (params || [])
      .filter((p) => p.enabled !== false && p.key && p.key.trim())
      .map((p) => `${encodeURIComponent(p.key.trim())}=${encodeURIComponent(p.value || "")}`)
      .join("&");
    return qs ? `${baseOnly}?${qs}` : baseOnly;
  }

  function syncUrlFromParams() {
    el("req-url").value = buildUrlWithParams(el("req-url").value, state.params);
  }

  function runHookScript(code, ctx) {
    if (!code || !code.trim()) return;
    try {
      const fn = new Function(
        "request",
        "headers",
        "params",
        "env",
        "response",
        "globalHeaders",
        "vars",
        "setEnvVar",
        code
      );
      fn(
        ctx.request,
        ctx.headers,
        ctx.params,
        ctx.env,
        ctx.response,
        state.globalHeaders,
        ctx.vars || {},
        RB.setActiveEnvVar
      );
    } catch (_) {
      for (const rawLine of code.split(/[\n;]+/)) {
        const line = rawLine.trim();
        if (!line || line.startsWith("//")) continue;
        const mBracket = line.match(/^(headers|params|vars)\s*\[\s*['"]([^'"]+)['"]\s*\]\s*=\s*['"]([^'"]*)['"]\s*$/);
        if (mBracket) {
          if (mBracket[1] === "vars") RB.setActiveEnvVar(mBracket[2], mBracket[3]);
          else ctx[mBracket[1]][mBracket[2]] = mBracket[3];
          continue;
        }
        const mDot = line.match(/^(headers|params|vars)\.([A-Za-z0-9_$-]+)\s*=\s*['"]([^'"]*)['"]\s*$/);
        if (mDot) {
          if (mDot[1] === "vars") RB.setActiveEnvVar(mDot[2], mDot[3]);
          else ctx[mDot[1]][mDot[2]] = mDot[3];
        }
      }
    }
  }

  function buildPreparedRequest() {
    const cfg = state.requestSettings || {};
    const ep = state.endpoints.find((x) => x.id === state.selectedEndpointId) || null;
    const vars = RB.collectEffectiveVariables(ep);
    const method = el("req-method").value;
    let url = RB.interpolateVars(el("req-url").value.trim(), vars);
    const headerMap = {};

    for (const gh of state.globalHeaders || []) {
      if (gh.enabled !== false && gh.key && gh.key.trim()) {
        headerMap[gh.key.trim()] = RB.interpolateVars(gh.value || "", vars);
      }
    }
    if (cfg.userAgent && cfg.userAgent.trim() && !Object.keys(headerMap).some((k) => k.toLowerCase() === "user-agent")) {
      headerMap["User-Agent"] = RB.interpolateVars(cfg.userAgent.trim(), vars);
    }
    for (const h of state.headers || []) {
      if (h.enabled !== false && h.key && h.key.trim()) {
        headerMap[h.key.trim()] = RB.interpolateVars(h.value || "", vars);
      }
    }

    const paramMap = {};
    for (const p of state.params || []) {
      if (p.enabled !== false && p.key && p.key.trim()) {
        paramMap[p.key.trim()] = RB.interpolateVars(p.value || "", vars);
      }
    }

    const bodyType = el("body-type").value;
    const rawBody = bodyType === "none" ? null : RB.interpolateVars(el("req-body").value, vars);
    const reqObj = { method, url, body: rawBody };

    if (cfg.enablePreScript && cfg.preScript && cfg.preScript.trim()) {
      runHookScript(cfg.preScript, {
        request: reqObj,
        headers: headerMap,
        params: paramMap,
        env: RB.activeEnvironment(),
        response: null,
        vars,
      });
      url = RB.interpolateVars(reqObj.url || url, vars);
      const extraQs = Object.entries(paramMap)
        .filter(([k]) => !state.params.some((p) => p.enabled !== false && p.key.trim() === k))
        .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
        .join("&");
      if (extraQs) {
        url += (url.includes("?") ? "&" : "?") + extraQs;
      }
    }

    return {
      method: reqObj.method || method,
      url,
      headers: Object.entries(headerMap),
      body: reqObj.body,
      timeoutMs: Number(cfg.timeoutMs) > 0 ? Number(cfg.timeoutMs) : undefined,
    };
  }

  function buildCurlCommand() {
    const prep = buildPreparedRequest();
    const cfg = state.requestSettings || {};
    const q = (s) => `'${String(s || "").replace(/'/g, `'\\''`)}'`;
    const parts = [`curl -X ${prep.method} ${q(prep.url)}`];
    for (const [k, v] of prep.headers) {
      parts.push(`-H ${q(`${k}: ${v}`)}`);
    }
    if (prep.body && !["GET", "HEAD"].includes(prep.method)) {
      let bodyStr = prep.body;
      if (cfg.compactCurlJson) {
        try {
          bodyStr = JSON.stringify(JSON.parse(bodyStr));
        } catch (_) {}
      }
      parts.push(`-d ${q(bodyStr)}`);
    }
    return cfg.multilineCurl ? parts.join(" \\\n  ") : parts.join(" ");
  }

  function sendCurrentRequest() {
    const cfg = state.requestSettings || {};
    const prep = buildPreparedRequest();

    state.seq += 1;
    const seq = state.seq;
    el("btn-send").disabled = true;
    el("btn-send").textContent = "Sending...";
    switchTab("response");
    el("resp-settings-banner").classList.add("hidden");
    const truncBanner = el("resp-truncated-banner");
    if (truncBanner) truncBanner.classList.add("hidden");
    el("resp-output").textContent = "正在请求...";

    if (cfg.saveHistory !== false) {
      state.history.unshift({
        method: prep.method,
        url: prep.url,
        headers: JSON.parse(JSON.stringify(state.headers)),
        params: JSON.parse(JSON.stringify(state.params)),
        bodyType: el("body-type").value,
        bodyText: el("req-body").value,
        ts: new Date().toLocaleTimeString(),
      });
      state.history = state.history.slice(0, 40);
      renderHistory();
      persistState();
    }

    post({
      op: "sendRequest",
      seq,
      method: prep.method,
      url: prep.url,
      headers: prep.headers,
      body: prep.body,
      timeoutMs: prep.timeoutMs,
    });
  }

  let responseExportJob = null;

  function formatByteSize(bytes) {
    const n = Number(bytes || 0);
    if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(2)} MiB`;
    if (n >= 1024) return `${(n / 1024).toFixed(1)} KiB`;
    return `${n} B`;
  }

  function decodeBase64ToBytes(b64) {
    if (!b64) return new Uint8Array(0);
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function setExportButtonsBusy(busy, label) {
    const btnFull = el("btn-export-full-resp");
    const btnToolbar = el("btn-export-resp");
    if (btnFull) {
      btnFull.disabled = busy;
      btnFull.textContent = busy ? label || "导出中..." : "导出完整响应";
    }
    if (btnToolbar) {
      btnToolbar.disabled = busy;
      btnToolbar.textContent = busy ? "导出中..." : "导出";
    }
  }

  function startExportResponse() {
    const resp = state.lastResponse;
    if (!resp || !resp.canExport) {
      showToast("当前没有可导出的响应内容");
      return;
    }
    if (!window.openidea || !window.openidea.saveFile) {
      showToast("当前 OpenIDEA 版本不支持文件导出对话框");
      return;
    }
    const filename = resp.exportFilename || "response.json";
    if (!resp.truncated && typeof resp.body === "string") {
      setExportButtonsBusy(true, "保存中...");
      Promise.resolve(window.openidea.saveFile({ name: filename, data: resp.body }))
        .then((savedPath) => {
          if (savedPath) showToast(`已导出响应: ${savedPath}`);
        })
        .catch((err) => showToast(`导出失败: ${err}`))
        .finally(() => setExportButtonsBusy(false));
      return;
    }

    responseExportJob = {
      seq: resp.seq,
      filename,
      chunks: [],
      received: 0,
      total: resp.sizeBytes || 0,
    };
    setExportButtonsBusy(true, "导出中...");
    post({ op: "exportResponseChunk", seq: resp.seq, offset: 0 });
  }

  function handleResponseExportChunk(msg) {
    if (!responseExportJob || (msg.seq && msg.seq !== responseExportJob.seq)) return;
    if (!msg.ok) {
      responseExportJob = null;
      setExportButtonsBusy(false);
      showToast(msg.error || "导出响应失败");
      return;
    }
    const chunkBytes = decodeBase64ToBytes(msg.chunkBase64 || "");
    responseExportJob.chunks.push(chunkBytes);
    responseExportJob.received += chunkBytes.length;
    if (msg.filename) responseExportJob.filename = msg.filename;
    const total = Number(msg.totalBytes || responseExportJob.total || responseExportJob.received);
    const pct = total > 0 ? Math.min(99, Math.round((responseExportJob.received * 100) / total)) : 0;
    setExportButtonsBusy(true, `导出中 ${pct}%`);

    if (!msg.done) {
      post({ op: "exportResponseChunk", seq: responseExportJob.seq, offset: msg.nextOffset });
      return;
    }

    const job = responseExportJob;
    responseExportJob = null;
    const merged = new Uint8Array(job.received);
    let pos = 0;
    for (const part of job.chunks) {
      merged.set(part, pos);
      pos += part.length;
    }
    setExportButtonsBusy(true, "等待保存...");
    Promise.resolve(window.openidea.saveFile({ name: job.filename, data: merged }))
      .then((savedPath) => {
        if (savedPath) {
          const suffix = msg.complete === false ? "（超过 64 MiB，已保存前 64 MiB）" : "";
          showToast(`已导出: ${savedPath}${suffix}`);
        }
      })
      .catch((err) => showToast(`导出失败: ${err}`))
      .finally(() => setExportButtonsBusy(false));
  }

  function renderResponse(resp) {
    responseExportJob = null;
    setExportButtonsBusy(false);
    el("btn-send").disabled = false;
    el("btn-send").textContent = "Send";
    state.lastResponse = resp;

    const pill = el("resp-status-pill");
    const badge = el("badge-status");
    if (resp.status > 0) {
      pill.textContent = `${resp.status}`;
      pill.className = "rb-status-pill " + (resp.status < 400 ? "st-ok" : "st-err");
      pill.classList.remove("hidden");
      badge.textContent = String(resp.status);
      badge.classList.remove("hidden");
    } else {
      pill.textContent = "ERR";
      pill.className = "rb-status-pill st-err";
      pill.classList.remove("hidden");
      badge.textContent = "ERR";
      badge.classList.remove("hidden");
    }

    el("resp-time").textContent = `${resp.elapsedMs || 0} ms`;
    el("resp-size").textContent = formatByteSize(resp.sizeBytes || 0);

    const exportBtn = el("btn-export-resp");
    if (exportBtn) exportBtn.classList.toggle("hidden", !resp.canExport);

    if (resp.needsSettingsHint) {
      el("resp-banner-text").textContent = resp.error || "需要授权网络域名";
      el("resp-settings-banner").classList.remove("hidden");
    } else {
      el("resp-settings-banner").classList.add("hidden");
    }

    const truncBanner = el("resp-truncated-banner");
    const truncText = el("resp-truncated-text");
    if (truncBanner && truncText) {
      if (resp.truncated && !resp.error) {
        const capHint = resp.exportCapped ? "（文件上限 64 MiB，将导出前 64 MiB）" : "";
        truncText.textContent = `响应体过大（总计 ${formatByteSize(resp.sizeBytes || 0)}），当前仅预览前 2 MiB${capHint}`;
        truncBanner.classList.remove("hidden");
      } else {
        truncBanner.classList.add("hidden");
      }
    }

    renderResponseContent();

    const cfg = state.requestSettings || {};
    if (cfg.enablePostScript && cfg.postScript && cfg.postScript.trim()) {
      const hdrMap = {};
      for (const [k, v] of resp.headers || []) hdrMap[k] = v;
      runHookScript(cfg.postScript, {
        request: null,
        headers: hdrMap,
        params: {},
        env: RB.activeEnvironment(),
        response: { status: resp.status, ok: resp.ok, body: resp.body, headers: hdrMap },
      });
    }
  }

  const RESP_SEARCH_MAX_MARKS = 1000;
  const RESP_SEARCH_MAX_COUNT = 50000;
  const respSearch = {
    open: false,
    query: "",
    dirty: false,
    caseSensitive: false,
    plainText: "",
    marks: [],
    totalMatches: 0,
    totalCapped: false,
    currentIdx: -1,
    timer: null,
  };

  function updateRespSearchCount() {
    const lbl = el("resp-search-count");
    if (!lbl) return;
    lbl.classList.remove("is-none");
    lbl.title = "";
    if (!respSearch.query) {
      lbl.textContent = "";
      return;
    }
    if (respSearch.totalMatches === 0) {
      lbl.textContent = "0 / 0";
      lbl.classList.add("is-none");
      return;
    }
    const cur = respSearch.currentIdx + 1;
    if (respSearch.totalMatches > respSearch.marks.length) {
      const totalLabel = respSearch.totalCapped ? `${RESP_SEARCH_MAX_COUNT}+` : String(respSearch.totalMatches);
      lbl.textContent = `${cur} / ${respSearch.marks.length} (共 ${totalLabel})`;
      lbl.title = `命中过多，仅高亮前 ${RESP_SEARCH_MAX_MARKS} 处，输入更精确关键字可定位全部`;
    } else {
      lbl.textContent = `${cur} / ${respSearch.marks.length}`;
    }
  }

  function applyRespSearchHighlight(keepCurrentScroll = false) {
    respSearch.dirty = false;
    const pre = el("resp-output");
    if (!pre) return;
    const text = respSearch.plainText || "";
    const query = respSearch.open ? respSearch.query : "";
    respSearch.marks = [];
    respSearch.totalMatches = 0;
    respSearch.totalCapped = false;
    respSearch.currentIdx = -1;

    if (!query || !text) {
      pre.textContent = text;
      updateRespSearchCount();
      return;
    }

    const haystack = respSearch.caseSensitive ? text : text.toLowerCase();
    const needle = respSearch.caseSensitive ? query : query.toLowerCase();
    const qLen = needle.length;
    if (qLen === 0) {
      pre.textContent = text;
      updateRespSearchCount();
      return;
    }

    const frag = document.createDocumentFragment();
    const marks = [];
    let pos = 0;
    let lastAppend = 0;
    let total = 0;
    let capped = false;

    while (pos <= haystack.length - qLen) {
      const hit = haystack.indexOf(needle, pos);
      if (hit === -1) break;
      total += 1;
      if (marks.length < RESP_SEARCH_MAX_MARKS) {
        if (hit > lastAppend) {
          frag.appendChild(document.createTextNode(text.slice(lastAppend, hit)));
        }
        const mark = document.createElement("mark");
        mark.className = "rb-resp-mark";
        mark.textContent = text.slice(hit, hit + qLen);
        frag.appendChild(mark);
        marks.push(mark);
        lastAppend = hit + qLen;
      }
      pos = hit + qLen;
      if (total >= RESP_SEARCH_MAX_COUNT) {
        capped = true;
        break;
      }
    }

    if (lastAppend < text.length) {
      frag.appendChild(document.createTextNode(text.slice(lastAppend)));
    }

    pre.replaceChildren(frag);
    respSearch.marks = marks;
    respSearch.totalMatches = total;
    respSearch.totalCapped = capped;

    if (marks.length > 0) {
      respSearch.currentIdx = 0;
      marks[0].classList.add("current");
      if (!keepCurrentScroll) {
        marks[0].scrollIntoView({ block: "center", inline: "nearest" });
      }
    }
    updateRespSearchCount();
  }

  function jumpRespMatch(delta) {
    const marks = respSearch.marks;
    if (!marks.length) return;
    if (respSearch.currentIdx >= 0 && respSearch.currentIdx < marks.length) {
      marks[respSearch.currentIdx].classList.remove("current");
    }
    const next = (respSearch.currentIdx + delta + marks.length) % marks.length;
    respSearch.currentIdx = next;
    marks[next].classList.add("current");
    marks[next].scrollIntoView({ block: "center", inline: "nearest" });
    updateRespSearchCount();
  }

  function openRespSearch(prefillSelection = false) {
    const bar = el("resp-search-bar");
    const inp = el("resp-search-input");
    if (!bar || !inp) return;
    respSearch.open = true;
    bar.classList.remove("hidden");
    if (prefillSelection) {
      const sel = window.getSelection ? String(window.getSelection() || "").trim() : "";
      if (sel && sel.length <= 120 && !sel.includes("\n")) {
        inp.value = sel;
        respSearch.query = sel;
        applyRespSearchHighlight(false);
      }
    }
    inp.focus();
    inp.select();
  }

  function closeRespSearch() {
    const bar = el("resp-search-bar");
    if (!respSearch.open) return;
    respSearch.open = false;
    if (bar) bar.classList.add("hidden");
    clearTimeout(respSearch.timer);
    applyRespSearchHighlight(true);
  }

  function renderResponseContent() {
    const resp = state.lastResponse;
    if (!resp) return;
    let text = "";
    if (resp.error) {
      text = resp.error;
    } else if (state.respViewMode === "headers") {
      text = (resp.headers || []).map(([k, v]) => `${k}: ${v}`).join("\n") || "(无响应头)";
    } else {
      try {
        const parsed = JSON.parse(resp.body);
        text = JSON.stringify(parsed, null, 2);
      } catch (_) {
        text = resp.body || "(空响应体)";
      }
    }
    respSearch.plainText = text;
    if (respSearch.open && respSearch.query) {
      applyRespSearchHighlight(false);
    } else {
      el("resp-output").textContent = text;
      respSearch.marks = [];
      respSearch.totalMatches = 0;
      respSearch.currentIdx = -1;
      updateRespSearchCount();
    }
  }

  function renderHistory() {
    const box = el("history-list");
    box.innerHTML = "";
    if (state.history.length === 0) {
      box.innerHTML = `<div class="rb-muted">暂无历史请求</div>`;
      return;
    }
    state.history.forEach((h) => {
      const row = document.createElement("div");
      row.className = "rb-history-row";
      row.innerHTML = `
        <span class="rb-method-tag ${RB.methodClass(h.method)}">${esc(h.method)}</span>
        <span class="rb-ep-path">${esc(h.url)}</span>
        <span class="rb-count-pill">${esc(h.ts || "")}</span>
      `;
      row.addEventListener("click", () => {
        el("req-method").value = h.method;
        el("req-url").value = h.url;
        state.headers = JSON.parse(JSON.stringify(h.headers || []));
        state.params = JSON.parse(JSON.stringify(h.params || []));
        el("body-type").value = h.bodyType || "json";
        el("req-body").value = h.bodyText || "";
        renderKvList("headers-list", state.headers, "headers");
        renderKvList("params-list", state.params, "params");
      });
      box.appendChild(row);
    });
  }

  function switchTab(name) {
    document.querySelectorAll(".rb-tab").forEach((b) => b.classList.toggle("active", b.dataset.tab === name));
    document.querySelectorAll(".rb-panel").forEach((p) => p.classList.toggle("active", p.id === `panel-${name}`));
  }

  const splitter = el("splitter");
  const treePane = el("tree-pane");
  const splitContainer = el("split-container");
  let dragging = false;
  splitter.addEventListener("mousedown", () => (dragging = true));
  window.addEventListener("mousemove", (e) => {
    if (!dragging) return;
    const rect = splitContainer.getBoundingClientRect();
    const pct = ((e.clientY - rect.top) / rect.height) * 100;
    treePane.style.height = `${Math.max(18, Math.min(78, pct))}%`;
  });
  window.addEventListener("mouseup", () => (dragging = false));

  document.querySelectorAll(".rb-tab").forEach((b) =>
    b.addEventListener("click", () => switchTab(b.dataset.tab))
  );
  el("btn-refresh").addEventListener("click", () => post({ op: "refresh" }));
  el("btn-open-settings-grant").addEventListener("click", () => post({ op: "openSettings" }));

  el("btn-new-req").addEventListener("click", () => {
    state.selectedEndpointId = null;
    el("req-method").value = "GET";
    el("req-url").value = RB.currentBaseUrl(null) + "/";
    state.headers = [{ key: "Content-Type", value: "application/json", enabled: true }];
    state.params = [];
    el("body-type").value = "none";
    el("req-body").value = "";
    el("selected-ep-hint").textContent = "新建请求";
    renderKvList("headers-list", state.headers, "headers");
    renderKvList("params-list", state.params, "params");
    RB.renderTree();
  });

  el("btn-copy-curl").addEventListener("click", () => {
    copyTextToClipboard(
      buildCurlCommand(),
      () => showToast("已复制 cURL 命令"),
      () => showToast("复制 cURL 失败")
    );
  });
  el("btn-send").addEventListener("click", sendCurrentRequest);
  el("req-url").addEventListener("keydown", (e) => {
    if (e.key === "Enter") sendCurrentRequest();
  });
  el("btn-add-header").addEventListener("click", () =>
    addAndFocusRow(state.headers, "headers-list", () => renderKvList("headers-list", state.headers, "headers"), {
      key: "",
      value: "",
      enabled: true,
    })
  );
  el("btn-add-param").addEventListener("click", () => {
    state.params.push({ key: "", value: "", enabled: true });
    renderKvList("params-list", state.params, "params");
  });
  el("btn-pretty-body").addEventListener("click", () => {
    try {
      const obj = JSON.parse(el("req-body").value);
      el("req-body").value = JSON.stringify(obj, null, 2);
    } catch (_) {}
  });
  el("btn-resp-mode").addEventListener("click", () => {
    state.respViewMode = state.respViewMode === "body" ? "headers" : "body";
    el("btn-resp-mode").textContent = state.respViewMode === "body" ? "Headers" : "Body";
    renderResponseContent();
  });
  el("btn-copy-resp").addEventListener("click", () => {
    const text = respSearch.plainText || el("resp-output").textContent;
    if (text) copyTextToClipboard(text, () => showToast("已复制响应内容"));
  });
  const btnRespSearch = el("btn-resp-search");
  if (btnRespSearch) {
    btnRespSearch.addEventListener("click", () => {
      if (respSearch.open) closeRespSearch();
      else openRespSearch(true);
    });
  }
  const respSearchInput = el("resp-search-input");
  if (respSearchInput) {
    respSearchInput.addEventListener("input", () => {
      respSearch.query = respSearchInput.value;
      respSearch.dirty = true;
      clearTimeout(respSearch.timer);
      respSearch.timer = setTimeout(() => applyRespSearchHighlight(false), 120);
    });
    respSearchInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        clearTimeout(respSearch.timer);
        if (respSearch.dirty || respSearch.query !== respSearchInput.value) {
          respSearch.query = respSearchInput.value;
          applyRespSearchHighlight(false);
        } else {
          jumpRespMatch(e.shiftKey ? -1 : 1);
        }
      } else if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        closeRespSearch();
      }
    });
  }
  const btnRespSearchCase = el("btn-resp-search-case");
  if (btnRespSearchCase) {
    btnRespSearchCase.addEventListener("click", () => {
      respSearch.caseSensitive = !respSearch.caseSensitive;
      btnRespSearchCase.classList.toggle("active", respSearch.caseSensitive);
      applyRespSearchHighlight(false);
    });
  }
  const btnRespSearchPrev = el("btn-resp-search-prev");
  if (btnRespSearchPrev) btnRespSearchPrev.addEventListener("click", () => jumpRespMatch(-1));
  const btnRespSearchNext = el("btn-resp-search-next");
  if (btnRespSearchNext) btnRespSearchNext.addEventListener("click", () => jumpRespMatch(1));
  const btnRespSearchClose = el("btn-resp-search-close");
  if (btnRespSearchClose) btnRespSearchClose.addEventListener("click", closeRespSearch);
  const btnExportResp = el("btn-export-resp");
  if (btnExportResp) btnExportResp.addEventListener("click", startExportResponse);
  const btnExportFullResp = el("btn-export-full-resp");
  if (btnExportFullResp) btnExportFullResp.addEventListener("click", startExportResponse);
  el("btn-clear-history").addEventListener("click", () => {
    state.history = [];
    renderHistory();
    persistState();
  });

  document.addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      const respPanel = el("panel-response");
      if (respPanel && respPanel.classList.contains("active")) {
        e.preventDefault();
        openRespSearch(true);
        return;
      }
    }
    if (e.key === "Escape") {
      RB.hideContextMenu();
      el("export-modal").classList.add("hidden");
      el("sync-modal").classList.add("hidden");
      if (!el("settings-modal").classList.contains("hidden")) {
        RB.closeSettingsModal(true);
      } else if (respSearch.open) {
        closeRespSearch();
      }
    }
  });

  window.openidea.onMessage((raw) => {
    let msg;
    try {
      msg = JSON.parse(raw);
    } catch (_) {
      return;
    }
    if (msg.op === "init") {
      state.projectRoot = msg.projectRoot || "";
      state.projectName = msg.projectName || "project";
      state.defaultBaseUrl = msg.defaultBaseUrl || "http://localhost:8080";
      state.endpoints = (msg.scan && msg.scan.endpoints) || [];
      state.webModules = (msg.scan && msg.scan.webModules) || [];
      state.detectedModuleBaseUrls = (msg.scan && msg.scan.moduleBaseUrls) || {};
      el("project-badge").textContent = state.projectName;
      el("scan-elapsed").textContent = msg.scan ? `${msg.scan.elapsedMs}ms` : "";

      if (msg.savedState) {
        if (Array.isArray(msg.savedState.environments) && msg.savedState.environments.length > 0) {
          state.environments = RB.normalizeEnvs(msg.savedState.environments);
        }
        if (msg.savedState.activeEnvId) state.activeEnvId = msg.savedState.activeEnvId;
        state.editingEnvId = state.activeEnvId || "auto";
        if (msg.savedState.schemaVersion >= 4 && RB.GROUP_MODES.includes(msg.savedState.groupMode)) {
          state.groupMode = msg.savedState.groupMode;
        } else {
          state.groupMode = "module_ctrl";
        }
        RB.syncGroupModeButton();
        if (Array.isArray(msg.savedState.history)) state.history = msg.savedState.history;
        if (msg.savedState.syncConfig && typeof msg.savedState.syncConfig === "object") {
          state.syncConfig = { ...state.syncConfig, ...msg.savedState.syncConfig };
        }
        if (Array.isArray(msg.savedState.globalVars)) state.globalVars = msg.savedState.globalVars;
        if (Array.isArray(msg.savedState.globalHeaders)) state.globalHeaders = msg.savedState.globalHeaders;
        if (msg.savedState.requestSettings && typeof msg.savedState.requestSettings === "object") {
          state.requestSettings = { ...state.requestSettings, ...msg.savedState.requestSettings };
        }
      }
      if (msg.scan && msg.scan.modules && msg.scan.modules.length <= 2) {
        msg.scan.modules.forEach((m) => state.expandedModules.add(m));
      }
      RB.renderEnvs();
      renderHistory();
      renderKvList("headers-list", state.headers, "headers");
      renderKvList("params-list", state.params, "params");
      RB.renderTree();
      if (msg.pendingSelectId) {
        const ep = state.endpoints.find((x) => x.id === msg.pendingSelectId);
        if (ep) selectEndpoint(ep, true);
      }
    } else if (msg.op === "scanProgress") {
      if (msg.projectRoot) state.projectRoot = msg.projectRoot;
      if (msg.projectName) {
        state.projectName = msg.projectName;
        el("project-badge").textContent = state.projectName;
      }
      const scanned = Number(msg.scanned || 0);
      const total = Number(msg.total || 0);
      const found = Number(msg.endpointsFound || 0);
      const pct = total > 0 ? Math.min(99, Math.round((scanned * 100) / total)) : 0;
      const statusText = `正在扫描接口... ${scanned}/${total} (${pct}%) · 已发现 ${found} 个`;
      const countLbl = el("tree-count-label");
      if (countLbl) countLbl.textContent = statusText;
      if (state.endpoints.length === 0) {
        const container = el("tree-list") || el("tree-scroll");
        if (container) {
          const box = document.createElement("div");
          box.className = "rb-muted";
          box.style.padding = "12px";
          box.textContent = statusText;
          container.replaceChildren(box);
        }
      }
      setTimeout(() => post({ op: "scanNext" }), 0);
    } else if (msg.op === "rescanNeeded") {
      post({ op: "refresh" });
    } else if (msg.op === "httpResponse") {
      renderResponse(msg);
    } else if (msg.op === "responseExportChunk") {
      handleResponseExportChunk(msg);
    } else if (RB.handleExportSyncMessage(msg)) {
      // handled in export-sync.js
    } else if (msg.op === "selectEndpoint") {
      const norm = (p) => String(p || "").replace(/\\/g, "/");
      const targetPath = norm(msg.filePath);
      const ep =
        state.endpoints.find((x) => x.id === msg.endpointId) ||
        (targetPath
          ? state.endpoints.find((x) => norm(x.filePath) === targetPath && x.line === msg.line)
          : null) ||
        (msg.httpMethod && msg.path
          ? state.endpoints.find((x) => x.httpMethod === msg.httpMethod && x.path === msg.path)
          : null);
      if (ep) {
        selectEndpoint(ep, true);
        post({ op: "clearPendingSelect" });
      } else {
        post({ op: "refresh" });
      }
    }
  });

  Object.assign(RB, { selectEndpoint, renderKvList });
  post({ op: "ready" });
})();
