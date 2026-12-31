// GlassPress UI — async Tauri bridge, smart controls, PDF.js compare slider,
// pixel-level fidelity meter, and interactive method inspector.
//
// Everything stays inside an IIFE so Tauri's global `isTauri` binding never
// collides with local symbols.

(() => {
  const STAGE_NAMES = {
    1: "Stage 1 · Document Metadata & Structure",
    2: "Stage 2 · Content Streams",
    3: "Stage 3 · Unused Resources",
    4: "Stage 4 · Object Sweep",
    5: "Stage 5 · Stream Deduplication",
    6: "Stage 6 · Stream Recompression",
    7: "Stage 7 · Smart Image Engine",
    8: "Stage 8 · Font Optimization",
    9: "Stage 9 · PDF 1.5 Structure & Layout",
  };

  const state = {
    loaded: null,
    inputBase64: null,
    result: null,
    lastSavedPath: null,
    methods: [],
    overrides: {},
    targetKb: 100,
    profile: "visual",
    viewMode: "split", // "split" | "side"
    pageNum: 1,
    totalPages: 1,
    zoom: "fit",
    splitPct: 50,
    beforePdf: null,
    afterPdf: null,
    renderEpoch: 0,
    compressing: false,
    logLines: [],
    logOpen: false,
  };

  function pad2(n) {
    return String(n).padStart(2, "0");
  }

  function nowTs() {
    const d = new Date();
    return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}.${String(
      d.getMilliseconds()
    ).padStart(3, "0")}`;
  }

  function appendLog(level, message) {
    const ts = nowTs();
    const entry = { ts, level: level || "info", message: String(message || "") };
    state.logLines.push(entry);
    if (state.logLines.length > 400) state.logLines.shift();

    const body = $("log-body");
    if (body) {
      if (state.logLines.length === 1) body.innerHTML = "";
      const row = document.createElement("div");
      row.className = `log-line log-${entry.level}`;
      const tsEl = document.createElement("span");
      tsEl.className = "log-ts";
      tsEl.textContent = `[${entry.ts}]`;
      row.appendChild(tsEl);
      row.appendChild(document.createTextNode(entry.message));
      body.appendChild(row);
      body.scrollTop = body.scrollHeight;
    }

    const badge = $("log-count-badge");
    if (badge) {
      badge.textContent = String(state.logLines.length);
      badge.classList.remove("hidden");
    }

    const cStatus = $("console-status");
    if (cStatus) cStatus.textContent = entry.message.slice(0, 72);
    const statusEl = $("compress-status");
    if (statusEl && state.compressing) statusEl.textContent = entry.message;
  }

  function setLogOpen(open) {
    state.logOpen = Boolean(open);
    const panel = $("log-console");
    const btn = $("log-toggle-btn");
    if (panel) panel.classList.toggle("hidden", !state.logOpen);
    if (btn) btn.setAttribute("aria-expanded", String(state.logOpen));
    if (state.logOpen) {
      const body = $("log-body");
      if (body) body.scrollTop = body.scrollHeight;
    }
  }

  function setLogRunning(running) {
    const topDot = $("log-live-dot");
    const cDot = $("console-dot");
    if (topDot) {
      topDot.classList.toggle("hidden", !running);
      topDot.classList.toggle("pulsing", running);
    }
    if (cDot) {
      cDot.classList.toggle("pulsing", running);
      cDot.classList.toggle("active-idle", !running);
    }
  }

  async function setupLogListener() {
    if (!inTauri()) return;
    const t = window.__TAURI__;
    const listen = t && t.event && t.event.listen;
    if (!listen) return;
    try {
      await listen("glasspress-log", (event) => {
        const p = event && event.payload;
        if (p && p.message) appendLog(p.level || "info", p.message);
      });
    } catch (_) {}
  }

  const $ = (id) => document.getElementById(id);

  function inTauri() {
    return typeof window.__TAURI__ !== "undefined";
  }

  function tauriInvoke() {
    const t = window.__TAURI__;
    return t && (t.invoke || (t.core && t.core.invoke));
  }

  async function invoke(cmd, args) {
    if (!inTauri()) {
      throw new Error("Tauri runtime is not available.");
    }
    const fn = tauriInvoke();
    if (!fn) throw new Error("Tauri invoke is unavailable.");
    return fn(cmd, args);
  }

  // ---------------------------------------------------------------- formatting
  function fmtBytes(n) {
    if (n === null || n === undefined || Number.isNaN(n)) return "—";
    const abs = Math.abs(n);
    if (abs < 1024) return `${Math.round(n)} B`;
    if (abs < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${(n / (1024 * 1024)).toFixed(2)} MB`;
  }

  function fmtTarget(kb) {
    if (kb >= 1024 && kb % 1024 === 0) return `${kb / 1024} MB`;
    return `${kb} KB`;
  }

  function errText(e) {
    return e && e.message ? e.message : String(e);
  }

  function setOpenError(msg) {
    const el = $("open-status");
    if (!el) return;
    if (msg) {
      el.textContent = msg;
      el.classList.remove("hidden");
    } else {
      el.textContent = "";
      el.classList.add("hidden");
    }
  }

  function updateCompressButtonLabel() {
    const lbl = $("compress-btn-label");
    if (lbl && !state.compressing) {
      lbl.textContent = `Compress under ${fmtTarget(state.targetKb)}`;
    }
  }

  // ---------------------------------------------------------------- PDF.js
  let pdfjsLibPromise = null;
  async function importPdfjs() {
    if (window.pdfjsLib && window.pdfjsLib.getDocument) return window.pdfjsLib;
    if (window.__PDFJS__) return window.__PDFJS__;
    try {
      return await import("./pdfjs/pdf.min.mjs");
    } catch (_) {
      return await import(
        "https://cdn.jsdelivr.net/npm/pdfjs-dist@4.10.38/build/pdf.min.mjs"
      );
    }
  }

  function loadPdfjs() {
    if (!pdfjsLibPromise) {
      pdfjsLibPromise = importPdfjs().then((lib) => {
        if (lib && lib.GlobalWorkerOptions && !lib.GlobalWorkerOptions.workerSrc) {
          lib.GlobalWorkerOptions.workerSrc = "pdfjs/pdf.worker.min.mjs";
        }
        return lib;
      });
    }
    return pdfjsLibPromise;
  }

  function b64ToBytes(b64) {
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    return bytes;
  }

  async function destroyPdfDoc(doc) {
    if (!doc) return;
    try {
      await doc.destroy();
    } catch (_) {}
  }

  async function loadPdfDocument(b64) {
    const pdfjs = await loadPdfjs();
    const task = pdfjs.getDocument({ data: b64ToBytes(b64) });
    return await task.promise;
  }

  function computeDisplayScale(page, containerWidth) {
    if (state.zoom !== "fit") {
      return parseFloat(state.zoom) || 1;
    }
    const base = page.getViewport({ scale: 1 });
    const maxW = Math.max(320, Math.min(containerWidth || 760, 900));
    const maxH = 540;
    return Math.min(maxW / base.width, maxH / base.height, 1.8);
  }

  async function drawPageToCanvas(pdf, pageNum, canvas, displayScale) {
    const page = await pdf.getPage(pageNum);
    const viewport = page.getViewport({ scale: displayScale });
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const cssW = Math.round(viewport.width);
    const cssH = Math.round(viewport.height);
    canvas.width = Math.round(cssW * dpr);
    canvas.height = Math.round(cssH * dpr);
    canvas.style.width = `${cssW}px`;
    canvas.style.height = `${cssH}px`;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = "#ffffff";
    ctx.fillRect(0, 0, cssW, cssH);
    await page.render({ canvasContext: ctx, viewport }).promise;
    return { cssW, cssH };
  }

  // Compute rendered pixel similarity (PSNR + % match) between before/after canvases
  function computeCanvasSimilarity(canvasA, canvasB) {
    try {
      const w = Math.min(canvasA.width, canvasB.width, 600);
      const h = Math.min(canvasA.height, canvasB.height, 800);
      if (w <= 0 || h <= 0) return null;
      const offA = document.createElement("canvas");
      const offB = document.createElement("canvas");
      offA.width = offB.width = w;
      offA.height = offB.height = h;
      const ctxA = offA.getContext("2d");
      const ctxB = offB.getContext("2d");
      ctxA.drawImage(canvasA, 0, 0, w, h);
      ctxB.drawImage(canvasB, 0, 0, w, h);
      const dataA = ctxA.getImageData(0, 0, w, h).data;
      const dataB = ctxB.getImageData(0, 0, w, h).data;
      let mse = 0;
      const step = 4; // sample every pixel (RGBA)
      let count = 0;
      for (let i = 0; i < dataA.length; i += step) {
        const dr = dataA[i] - dataB[i];
        const dg = dataA[i + 1] - dataB[i + 1];
        const db = dataA[i + 2] - dataB[i + 2];
        mse += dr * dr + dg * dg + db * db;
        count += 3;
      }
      mse /= Math.max(1, count);
      if (mse < 0.001) return { identical: true, psnr: 99, pct: 100 };
      const psnr = 10 * Math.log10((255 * 255) / mse);
      const pct = Math.max(0, Math.min(100, 100 - (Math.sqrt(mse) / 255) * 100));
      return { identical: false, psnr, pct };
    } catch (_) {
      return null;
    }
  }

  function updatePager() {
    $("page-indicator").textContent = `Page ${state.pageNum} / ${state.totalPages}`;
    $("prev-page-btn").disabled = state.pageNum <= 1;
    $("next-page-btn").disabled = state.pageNum >= state.totalPages;
  }

  async function renderCurrentView() {
    if (!state.beforePdf) return;
    const epoch = ++state.renderEpoch;
    const simBadge = $("page-sim-badge");
    const hasAfter = Boolean(state.afterPdf && state.result);

    $("single-preview").classList.toggle("hidden", hasAfter);
    $("view-mode-group").classList.toggle("hidden", !hasAfter);
    $("split-preview").classList.toggle("hidden", !hasAfter || state.viewMode !== "split");
    $("side-preview").classList.toggle("hidden", !hasAfter || state.viewMode !== "side");

    try {
      const pBefore = await state.beforePdf.getPage(state.pageNum);
      if (epoch !== state.renderEpoch) return;

      if (!hasAfter) {
        simBadge.classList.add("hidden");
        const stageW = $("single-stage").clientWidth - 40;
        const scale = computeDisplayScale(pBefore, stageW);
        await drawPageToCanvas(state.beforePdf, state.pageNum, $("single-canvas"), scale);
        return;
      }

      const afterPageNum = Math.min(state.pageNum, state.afterPdf.numPages);
      let cA, cB;
      if (state.viewMode === "split") {
        const stageW = $("split-preview").clientWidth - 40;
        const scale = computeDisplayScale(pBefore, stageW);
        cA = $("split-before-canvas");
        cB = $("split-after-canvas");
        const sizeA = await drawPageToCanvas(state.beforePdf, state.pageNum, cA, scale);
        if (epoch !== state.renderEpoch) return;
        await drawPageToCanvas(state.afterPdf, afterPageNum, cB, scale);
        if (epoch !== state.renderEpoch) return;
        const container = $("split-container");
        container.style.width = `${sizeA.cssW}px`;
        container.style.height = `${sizeA.cssH}px`;
        applySplit(state.splitPct);
      } else {
        const stageW = ($("side-preview").clientWidth / 2) - 48;
        const scale = computeDisplayScale(pBefore, stageW);
        cA = $("before-canvas");
        cB = $("after-canvas");
        await drawPageToCanvas(state.beforePdf, state.pageNum, cA, scale);
        if (epoch !== state.renderEpoch) return;
        await drawPageToCanvas(state.afterPdf, afterPageNum, cB, scale);
        if (epoch !== state.renderEpoch) return;
      }

      const sim = computeCanvasSimilarity(cA, cB);
      if (sim && epoch === state.renderEpoch) {
        simBadge.classList.remove("hidden");
        if (sim.identical) {
          simBadge.textContent = "Pixels: 100% identical";
          simBadge.className = "badge badge-emerald tabular";
        } else {
          simBadge.textContent = `Page fidelity: ${sim.psnr.toFixed(1)} dB (${sim.pct.toFixed(1)}%)`;
          simBadge.className =
            sim.psnr >= 35
              ? "badge badge-emerald tabular"
              : sim.psnr >= 28
              ? "badge badge-sky tabular"
              : "badge badge-amber tabular";
        }
      }
    } catch (e) {
      console.error("Preview render error", e);
    }
  }

  function applySplit(pct) {
    const clamped = Math.max(0, Math.min(100, pct));
    state.splitPct = clamped;
    $("split-before-clip").style.width = `${clamped}%`;
    $("split-handle").style.left = `${clamped}%`;
    $("split-handle").setAttribute("aria-valuenow", String(Math.round(clamped)));
  }

  async function resetToDropzone() {
    await destroyPdfDoc(state.beforePdf);
    await destroyPdfDoc(state.afterPdf);
    state.beforePdf = null;
    state.afterPdf = null;
    state.loaded = null;
    state.inputBase64 = null;
    state.result = null;
    state.lastSavedPath = null;
    state.pageNum = 1;
    state.totalPages = 1;
    state.renderEpoch++;

    setOpenError("");
    $("workspace-view").classList.add("hidden");
    $("results-banner").classList.add("hidden");
    $("diag-panel").classList.add("hidden");
    $("top-open-btn").classList.add("hidden");
    $("top-save-btn").classList.add("hidden");
    $("reveal-btn").classList.add("hidden");
    $("raster-btn").classList.add("hidden");
    $("another-btn").classList.add("hidden");
    $("another-btn").className = "btn btn-ghost hidden";
    $("save-status").textContent = "";
    $("compress-status").textContent = "";
    $("drop-view").classList.remove("hidden");
    appendLog("info", "Ready for another PDF.");
  }

  // ---------------------------------------------------------------- load & open
  async function showLoaded(loaded) {
    await destroyPdfDoc(state.beforePdf);
    await destroyPdfDoc(state.afterPdf);
    state.beforePdf = null;
    state.afterPdf = null;
    state.loaded = loaded;
    state.inputBase64 = loaded.input_base64;
    state.result = null;
    state.lastSavedPath = null;
    state.pageNum = 1;
    state.totalPages = Math.max(1, loaded.info.pages || 1);

    setOpenError("");
    $("drop-view").classList.add("hidden");
    $("workspace-view").classList.remove("hidden");
    $("results-banner").classList.add("hidden");
    $("diag-panel").classList.add("hidden");
    $("top-open-btn").classList.remove("hidden");
    $("top-save-btn").classList.add("hidden");
    $("reveal-btn").classList.add("hidden");
    $("raster-btn").classList.add("hidden");
    $("another-btn").classList.add("hidden");
    $("another-btn").className = "btn btn-ghost hidden";
    $("save-status").textContent = "";
    $("compress-status").textContent = "";

    $("doc-name").textContent = loaded.name;
    $("doc-name").title = loaded.path || loaded.name;
    $("doc-details").textContent =
      `${loaded.info.pages} page${loaded.info.pages === 1 ? "" : "s"} · ` +
      `${loaded.info.images} image${loaded.info.images === 1 ? "" : "s"} · ` +
      `${loaded.info.fonts} font${loaded.info.fonts === 1 ? "" : "s"}` +
      (loaded.info.version ? ` · PDF ${loaded.info.version}` : "");
    $("doc-size-pill").textContent = fmtBytes(loaded.info.size);

    updatePager();
    updateCompressButtonLabel();

    if (state.inputBase64) {
      try {
        state.beforePdf = await loadPdfDocument(state.inputBase64);
        state.totalPages = state.beforePdf.numPages;
        updatePager();
        await renderCurrentView();
      } catch (e) {
        console.error("PDF preview failed", e);
      }
    }
  }

  async function openPdfPath(path) {
    if (!path || !path.toLowerCase().endsWith(".pdf")) return;
    try {
      const loaded = await invoke("load_pdf", { path });
      await showLoaded(loaded);
    } catch (e) {
      setOpenError("Could not open PDF: " + errText(e));
      $("compress-status").textContent = "Open error: " + errText(e);
    }
  }

  async function browse() {
    try {
      if (inTauri()) {
        const loaded = await invoke("open_pdf_dialog");
        if (loaded) await showLoaded(loaded);
      } else {
        $("file-input").click();
      }
    } catch (e) {
      setOpenError("Could not open PDF: " + errText(e));
    }
  }

  // ---------------------------------------------------------------- compress
  function buildOptions() {
    const qVal = parseInt($("opt-quality").value, 10);
    const dimVal = parseInt($("opt-maxdim").value, 10);
    const overrides = { ...state.overrides };
    if (!$("opt-objstm").checked) {
      overrides["object-streams"] = false;
      overrides["xref-stream"] = false;
    }
    return {
      targetKb: state.targetKb,
      profile: state.profile,
      overrides,
      maxImageDim: dimVal > 0 ? dimVal : null,
      jpegQuality: qVal > 0 ? qVal : null,
      forceOptimize: $("opt-force").checked,
      smartDpi: $("opt-smart-dpi").checked,
      grayscaleDetect: $("opt-grayscale").checked,
    };
  }

  async function compress() {
    if (!state.loaded || state.compressing) return;
    state.compressing = true;
    const btn = $("compress-btn");
    const cancelBtn = $("cancel-btn");
    const lbl = $("compress-btn-label");
    const spin = $("compress-spinner");
    btn.disabled = true;
    if (cancelBtn) cancelBtn.classList.remove("hidden");
    lbl.textContent = "Compressing…";
    spin.classList.remove("hidden");
    setLogRunning(true);
    $("compress-status").textContent = "Running optimization pipeline…";
    appendLog("info", `Compressing ${state.loaded.name} → target ${fmtTarget(state.targetKb)} (${state.profile})`);

    try {
      const result = await invoke("compress_pdf", { options: buildOptions() });
      state.result = result;
      state.lastSavedPath = null;
      $("reveal-btn").classList.add("hidden");
      $("another-btn").classList.remove("hidden");
      $("another-btn").className = "btn btn-ghost";
      $("save-status").textContent = "";

      // Load compressed preview PDF
      await destroyPdfDoc(state.afterPdf);
      state.afterPdf = null;
      try {
        state.afterPdf = await loadPdfDocument(result.output_bytes_b64);
      } catch (e) {
        console.error("After PDF parse failed", e);
        appendLog("warn", "After preview failed to render: " + errText(e));
      }

      renderResults(result);
      await renderCurrentView();

      const autoRaster = Boolean($("opt-auto-raster") && $("opt-auto-raster").checked);
      if (!result.hit_target && autoRaster && state.beforePdf) {
        appendLog("warn", `Still ${fmtBytes(result.compressed_size)} > ${fmtTarget(state.targetKb)} — running guaranteed rasterize fallback…`);
        state.compressing = false;
        await forceRasterize();
        return;
      }

      $("compress-status").textContent = result.already_under_target
        ? "Already under target — original kept untouched."
        : `Done in ${result.elapsed_ms.toFixed(0)} ms · ${result.methods.length} method${result.methods.length === 1 ? "" : "s"} applied.`;
    } catch (e) {
      $("compress-status").textContent = "Error: " + errText(e);
      appendLog("error", errText(e));
    } finally {
      state.compressing = false;
      btn.disabled = false;
      if (cancelBtn) cancelBtn.classList.add("hidden");
      spin.classList.add("hidden");
      setLogRunning(false);
      updateCompressButtonLabel();
    }
  }

  function renderResults(r) {
    $("results-banner").classList.remove("hidden");
    $("diag-panel").classList.remove("hidden");
    $("top-save-btn").classList.remove("hidden");

    // Target badge
    const badge = $("target-badge");
    const tgtLabel = fmtBytes(r.target_bytes);
    if (r.already_under_target) {
      badge.className = "badge badge-sky";
      badge.textContent = `Already under ${tgtLabel}`;
    } else if (r.hit_target) {
      badge.className = "badge badge-emerald";
      badge.textContent = `✓ Under ${tgtLabel}`;
    } else {
      badge.className = "badge badge-amber";
      badge.textContent = `Best lossless-safe · ${fmtBytes(r.compressed_size)}`;
    }

    const psnrBadge = $("psnr-badge");
    if (r.avg_psnr_db !== null && r.avg_psnr_db !== undefined) {
      psnrBadge.classList.remove("hidden");
      psnrBadge.textContent = r.avg_psnr_db >= 90 ? "Lossless images" : `Avg ${r.avg_psnr_db.toFixed(1)} dB PSNR`;
    } else {
      psnrBadge.classList.add("hidden");
    }

    const rasterBtn = $("raster-btn");
    if (rasterBtn) {
      rasterBtn.classList.toggle("hidden", r.hit_target);
      rasterBtn.textContent = `Force under ${fmtTarget(state.targetKb)} (no-mercy image mode)`;
    }

    $("objstm-badge").classList.toggle("hidden", !r.used_objstm);

    // Formatted KPIs
    const savedBytes = Math.max(0, r.original_size - r.compressed_size);
    $("stat-orig").textContent = fmtBytes(r.original_size);
    $("stat-orig").title = `${r.original_size.toLocaleString()} bytes`;
    $("stat-out").textContent = fmtBytes(r.compressed_size);
    $("stat-out").title = `${r.compressed_size.toLocaleString()} bytes`;
    $("stat-saved").textContent = fmtBytes(savedBytes);
    $("stat-pct").textContent = r.savings_pct > 0 ? `-${r.savings_pct.toFixed(1)}%` : "0%";
    $("stat-fidelity").textContent =
      r.images_optimized === 0
        ? "Lossless"
        : r.avg_psnr_db && r.avg_psnr_db >= 90
        ? "Lossless"
        : r.avg_psnr_db
        ? `${r.avg_psnr_db.toFixed(1)} dB`
        : "High";
    $("stat-time").textContent = r.elapsed_ms ? `${Math.round(r.elapsed_ms)} ms` : "—";

    // Preview labels
    $("split-before-label").textContent = `Original · ${fmtBytes(r.original_size)}`;
    $("split-after-label").textContent = `Compressed · ${fmtBytes(r.compressed_size)}`;
    $("before-size").textContent = fmtBytes(r.original_size);
    $("after-size").textContent = fmtBytes(r.compressed_size);

    // Ratio bar
    const ratio = r.original_size > 0 ? Math.min(100, (r.compressed_size / r.original_size) * 100) : 100;
    const tgtPos = r.original_size > 0 ? Math.min(100, (r.target_bytes / r.original_size) * 100) : 100;
    $("ratio-fill").style.width = `${Math.max(2, ratio)}%`;
    $("ratio-target-marker").style.left = `${tgtPos}%`;
    $("ratio-target-marker").style.display = r.target_bytes < r.original_size ? "block" : "none";
    $("ratio-left").textContent = `${fmtBytes(r.compressed_size)} of ${fmtBytes(r.original_size)} (${ratio.toFixed(1)}%)`;

    // Stage breakdown chart
    const stageOut = $("stage-bars");
    stageOut.innerHTML = "";
    const stages = r.stages || [];
    if (!stages.length) {
      stageOut.innerHTML = `<p class="muted">No optimization stages were needed.</p>`;
    } else {
      const maxSaved = Math.max(1, ...stages.map((s) => Math.max(0, s.bytes_saved)));
      for (const s of stages) {
        const row = document.createElement("div");
        row.className = "stage-row";
        const pct = Math.max(0, s.bytes_saved) / maxSaved * 100;
        const sign = s.bytes_saved > 0 ? "-" : s.bytes_saved < 0 ? "+" : "";
        row.innerHTML =
          `<div class="stage-name">${escapeHtml(s.name)}</div>` +
          `<div class="stage-track"><div class="stage-bar-fill" style="width:${Math.max(s.bytes_saved > 0 ? 3 : 0, pct)}%"></div></div>` +
          `<div class="stage-saved tabular ${s.bytes_saved > 0 ? "pos" : ""}">${sign}${fmtBytes(Math.abs(s.bytes_saved))}</div>` +
          `<div class="stage-ms tabular">${s.ms.toFixed(0)} ms</div>`;
        stageOut.appendChild(row);
      }
    }

    // QA checks
    const qaGrid = $("qa-grid");
    qaGrid.innerHTML = "";
    const checks = (r.qa && r.qa.checks) || [];
    $("qa-tab-badge").textContent = r.qa && r.qa.ok ? `${checks.length} OK` : "Issues";
    for (const c of checks) {
      const item = document.createElement("div");
      item.className = `qa-item ${c.ok ? "ok" : "fail"}`;
      item.innerHTML =
        `<div class="qa-dot">${c.ok ? "✓" : "!"}</div>` +
        `<div><div class="qa-title">${escapeHtml(c.name)}</div><div class="qa-detail">${escapeHtml(c.detail)}</div></div>`;
      qaGrid.appendChild(item);
    }

    // Methods inspector
    $("methods-tab-badge").textContent = String((r.methods || []).length);
    renderCatalogue();
  }

  function escapeHtml(str) {
    return String(str)
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;")
      .replaceAll('"', "&quot;");
  }

  async function ensureCatalogueLoaded() {
    if (state.methods.length) return;
    try {
      state.methods = (await invoke("get_methods")) || [];
    } catch (e) {
      console.error("Failed to fetch methods", e);
    }
  }

  function renderCatalogue() {
    const out = $("catalogue-list");
    if (!out) return;
    out.innerHTML = "";
    const query = ($("method-search").value || "").trim().toLowerCase();
    const applied = new Set(((state.result && state.result.methods) || []).map((m) => m.id));

    const overrideKeys = Object.keys(state.overrides);
    $("override-count").textContent = overrideKeys.length
      ? `${overrideKeys.length} custom override${overrideKeys.length === 1 ? "" : "s"} (click Compress to apply)`
      : "";

    const byStage = new Map();
    for (const m of state.methods) {
      if (
        query &&
        !m.name.toLowerCase().includes(query) &&
        !m.id.toLowerCase().includes(query) &&
        !m.description.toLowerCase().includes(query)
      ) {
        continue;
      }
      if (!byStage.has(m.stage)) byStage.set(m.stage, []);
      byStage.get(m.stage).push(m);
    }

    const stages = Array.from(byStage.keys()).sort((a, b) => a - b);
    if (!stages.length) {
      out.innerHTML = `<p class="muted">No methods match "${escapeHtml(query)}".</p>`;
      return;
    }

    for (const st of stages) {
      const group = document.createElement("div");
      const title = document.createElement("div");
      title.className = "stage-group-title";
      title.textContent = STAGE_NAMES[st] || `Stage ${st}`;
      group.appendChild(title);

      const grid = document.createElement("div");
      grid.className = "method-grid";
      for (const m of byStage.get(st)) {
        const isApplied = applied.has(m.id);
        const enabled = Object.prototype.hasOwnProperty.call(state.overrides, m.id)
          ? state.overrides[m.id]
          : m.default;
        const card = document.createElement("label");
        card.className = `method-card${isApplied ? " applied" : ""}`;
        const cb = document.createElement("input");
        cb.type = "checkbox";
        cb.checked = enabled;
        cb.addEventListener("change", () => {
          if (cb.checked === m.default) {
            delete state.overrides[m.id];
          } else {
            state.overrides[m.id] = cb.checked;
          }
          const cnt = Object.keys(state.overrides).length;
          $("override-count").textContent = cnt
            ? `${cnt} custom override${cnt === 1 ? "" : "s"} (click Compress to apply)`
            : "";
        });

        const info = document.createElement("div");
        info.style.flex = "1";
        info.style.minWidth = "0";
        info.innerHTML =
          `<div class="method-name">${escapeHtml(m.name)}</div>` +
          `<div class="method-desc">${escapeHtml(m.description)}</div>`;
        card.appendChild(cb);
        card.appendChild(info);
        if (isApplied) {
          const tag = document.createElement("span");
          tag.className = "method-tag";
          tag.textContent = "Applied";
          card.appendChild(tag);
        }
        grid.appendChild(card);
      }
      group.appendChild(grid);
      out.appendChild(group);
    }
  }

  async function forceRasterize() {
    if (!state.beforePdf || state.compressing) return;
    state.compressing = true;
    const btn = $("raster-btn");
    const cBtn = $("compress-btn");
    const cancelBtn = $("cancel-btn");
    btn.disabled = true;
    cBtn.disabled = true;
    if (cancelBtn) cancelBtn.classList.remove("hidden");
    setLogRunning(true);
    const grayscale = Boolean($("opt-raster-gray") && $("opt-raster-gray").checked);
    appendLog("info", `Rendering ${state.beforePdf.numPages} page(s) to reduce PDF density toward ${fmtTarget(state.targetKb)}…`);

    try {
      const n = state.beforePdf.numPages;
      const pages = [];
      for (let i = 1; i <= n; i++) {
        appendLog("info", `Rendering page ${i}/${n}…`);
        const page = await state.beforePdf.getPage(i);
        const base = page.getViewport({ scale: 1 });
        // Render at ~126 DPI (1.75×) for razor-sharp adaptive 1-bit strokes before Rust binary-searches to budget.
        const vp = page.getViewport({ scale: 1.75 });
        const canvas = document.createElement("canvas");
        canvas.width = Math.max(1, Math.round(vp.width));
        canvas.height = Math.max(1, Math.round(vp.height));
        const ctx = canvas.getContext("2d");
        ctx.fillStyle = "#ffffff";
        ctx.fillRect(0, 0, canvas.width, canvas.height);
        await page.render({ canvasContext: ctx, viewport: vp }).promise;
        const dataUrl = canvas.toDataURL("image/jpeg", 0.92);
        const jpegB64 = dataUrl.split(",")[1] || "";
        pages.push({ jpegB64, widthPt: base.width, heightPt: base.height });
      }

      const result = await invoke("build_raster_pdf", {
        pages,
        targetKb: state.targetKb,
        grayscale,
      });
      state.result = result;
      state.lastSavedPath = null;
      $("reveal-btn").classList.add("hidden");
      $("another-btn").classList.remove("hidden");
      $("another-btn").className = "btn btn-ghost";
      $("save-status").textContent = "";

      await destroyPdfDoc(state.afterPdf);
      state.afterPdf = await loadPdfDocument(result.output_bytes_b64);
      renderResults(result);
      await renderCurrentView();
      $("compress-status").textContent = `Density-reduced PDF ready: ${fmtBytes(result.compressed_size)}`;
    } catch (e) {
      $("compress-status").textContent = "Error: " + errText(e);
      appendLog("error", errText(e));
    } finally {
      state.compressing = false;
      btn.disabled = false;
      cBtn.disabled = false;
      if (cancelBtn) cancelBtn.classList.add("hidden");
      setLogRunning(false);
    }
  }

  // ---------------------------------------------------------------- save & reveal
  async function saveOutput() {
    if (!state.result) return;
    try {
      const path = await invoke("save_output_dialog");
      if (path) {
        state.lastSavedPath = path;
        $("save-status").textContent = `Saved to ${path}`;
        $("reveal-btn").classList.remove("hidden");
        const anotherBtn = $("another-btn");
        if (anotherBtn) {
          anotherBtn.className = "btn btn-primary";
        }
      }
    } catch (e) {
      $("save-status").textContent = "Save failed: " + errText(e);
    }
  }

  async function revealSaved() {
    try {
      await invoke("reveal_file", { path: state.lastSavedPath });
    } catch (e) {
      $("save-status").textContent = errText(e);
    }
  }

  // ---------------------------------------------------------------- drag & drop
  async function resolveDragDropWebview() {
    const t = window.__TAURI__;
    const attempts = [
      () => t.webviewWindow && t.webviewWindow.getCurrentWebviewWindow(),
      () => t.webview && t.webview.getCurrentWebview(),
    ];
    for (const attempt of attempts) {
      try {
        const wv = await attempt();
        if (wv && typeof wv.onDragDropEvent === "function") return wv;
      } catch (_) {}
    }
    return null;
  }

  function setupDragDrop() {
    if (!inTauri()) return;
    resolveDragDropWebview()
      .then((webview) => {
        if (!webview) return;
        const overlay = $("drag-overlay");
        const dz = $("dropzone");
        webview.onDragDropEvent((event) => {
          const payload = event.payload || {};
          if (payload.type === "enter" || payload.type === "over") {
            overlay.classList.remove("hidden");
            if (dz) dz.classList.add("dragover");
          } else if (payload.type === "leave") {
            overlay.classList.add("hidden");
            if (dz) dz.classList.remove("dragover");
          } else if (payload.type === "drop") {
            overlay.classList.add("hidden");
            if (dz) dz.classList.remove("dragover");
            const paths = payload.paths || [];
            const pdfPath = paths.find((p) => p.toLowerCase().endsWith(".pdf"));
            if (pdfPath) openPdfPath(pdfPath);
          }
        });
      })
      .catch(() => {});
  }

  // ---------------------------------------------------------------- split slider drag
  function setupSplitSlider() {
    const container = $("split-container");
    const handle = $("split-handle");
    let dragging = false;

    const updateFromClientX = (clientX) => {
      const rect = container.getBoundingClientRect();
      if (rect.width <= 0) return;
      applySplit(((clientX - rect.left) / rect.width) * 100);
    };

    handle.addEventListener("pointerdown", (e) => {
      dragging = true;
      handle.setPointerCapture(e.pointerId);
      updateFromClientX(e.clientX);
    });
    handle.addEventListener("pointermove", (e) => {
      if (dragging) updateFromClientX(e.clientX);
    });
    handle.addEventListener("pointerup", (e) => {
      dragging = false;
      try {
        handle.releasePointerCapture(e.pointerId);
      } catch (_) {}
    });
    handle.addEventListener("keydown", (e) => {
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        applySplit(state.splitPct - 4);
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        applySplit(state.splitPct + 4);
      }
    });
  }

  // ---------------------------------------------------------------- init wiring
  document.addEventListener("DOMContentLoaded", () => {
    ensureCatalogueLoaded();
    setupLogListener();

    $("log-toggle-btn").addEventListener("click", () => setLogOpen(!state.logOpen));
    $("log-close-btn").addEventListener("click", () => setLogOpen(false));
    $("log-clear-btn").addEventListener("click", () => {
      state.logLines = [];
      $("log-body").innerHTML = `<div class="log-line log-muted">Log cleared.</div>`;
      $("log-count-badge").classList.add("hidden");
    });
    $("log-copy-btn").addEventListener("click", async () => {
      const text = state.logLines.map((l) => `[${l.ts}] [${l.level}] ${l.message}`).join("\n");
      try {
        await navigator.clipboard.writeText(text);
        $("console-status").textContent = "Copied to clipboard";
      } catch (_) {}
    });
    $("cancel-btn").addEventListener("click", () => {
      appendLog("warn", "Cancel requested…");
      invoke("cancel_compress").catch(() => {});
    });

    $("browse-btn").addEventListener("click", (e) => {
      e.stopPropagation();
      browse();
    });
    $("dropzone").addEventListener("click", (e) => {
      if (e.target.closest("#browse-btn")) return;
      browse();
    });
    $("dropzone").addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        browse();
      }
    });

    $("top-open-btn").addEventListener("click", browse);
    $("top-save-btn").addEventListener("click", saveOutput);
    $("save-btn").addEventListener("click", saveOutput);
    $("reveal-btn").addEventListener("click", revealSaved);
    $("raster-btn").addEventListener("click", forceRasterize);
    $("another-btn").addEventListener("click", resetToDropzone);
    $("compress-btn").addEventListener("click", compress);

    // Target presets
    const presetBtns = Array.from(document.querySelectorAll("#target-presets .chip"));
    const customInput = $("custom-kb-input");
    presetBtns.forEach((btn) => {
      btn.addEventListener("click", () => {
        presetBtns.forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        customInput.value = "";
        state.targetKb = parseInt(btn.dataset.kb, 10) || 100;
        updateCompressButtonLabel();
      });
    });
    customInput.addEventListener("input", () => {
      const v = parseInt(customInput.value, 10);
      if (v >= 10 && v <= 50000) {
        presetBtns.forEach((b) => b.classList.remove("active"));
        state.targetKb = v;
        updateCompressButtonLabel();
      }
    });

    // Profile selector
    const profileBtns = Array.from(document.querySelectorAll("#profile-group .seg"));
    profileBtns.forEach((btn) => {
      btn.addEventListener("click", () => {
        profileBtns.forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        state.profile = btn.dataset.profile;
      });
    });

    // Advanced drawer toggle
    $("adv-toggle").addEventListener("click", () => {
      const drawer = $("adv-drawer");
      const open = drawer.classList.toggle("hidden") === false;
      $("adv-toggle").setAttribute("aria-expanded", String(open));
    });
    $("opt-quality").addEventListener("input", (e) => {
      const v = parseInt(e.target.value, 10);
      $("opt-quality-val").textContent = v === 0 ? "Auto" : String(v);
    });

    // View mode toggle (split / side-by-side)
    const modeBtns = Array.from(document.querySelectorAll("#view-mode-group .seg"));
    modeBtns.forEach((btn) => {
      btn.addEventListener("click", () => {
        modeBtns.forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        state.viewMode = btn.dataset.mode;
        renderCurrentView();
      });
    });

    // Pagination & Zoom
    $("prev-page-btn").addEventListener("click", () => {
      if (state.pageNum > 1) {
        state.pageNum--;
        updatePager();
        renderCurrentView();
      }
    });
    $("next-page-btn").addEventListener("click", () => {
      if (state.pageNum < state.totalPages) {
        state.pageNum++;
        updatePager();
        renderCurrentView();
      }
    });
    $("zoom-select").addEventListener("change", (e) => {
      state.zoom = e.target.value;
      renderCurrentView();
    });

    // Diagnostics tabs
    const tabs = Array.from(document.querySelectorAll(".diag-tabs .tab"));
    tabs.forEach((tab) => {
      tab.addEventListener("click", async () => {
        tabs.forEach((t) => t.classList.remove("active"));
        tab.classList.add("active");
        const target = tab.dataset.tab;
        for (const id of ["stages", "qa", "methods"]) {
          $(`tab-${id}`).classList.toggle("hidden", id !== target);
        }
        if (target === "methods") {
          await ensureCatalogueLoaded();
          renderCatalogue();
        }
      });
    });
    $("method-search").addEventListener("input", renderCatalogue);
    $("reset-overrides-btn").addEventListener("click", () => {
      state.overrides = {};
      renderCatalogue();
    });

    // File input fallback (reads bytes directly via load_pdf_bytes)
    $("file-input").addEventListener("change", async (e) => {
      const f = e.target.files && e.target.files[0];
      if (!f) return;
      if (f.path && inTauri()) {
        await openPdfPath(f.path);
      } else if (inTauri()) {
        const buf = await f.arrayBuffer();
        const bytes = new Uint8Array(buf);
        let bin = "";
        for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
        try {
          const loaded = await invoke("load_pdf_bytes", {
            name: f.name,
            bytesB64: btoa(bin),
          });
          await showLoaded(loaded);
        } catch (err) {
          setOpenError("Could not open PDF: " + errText(err));
        }
      }
      e.target.value = "";
    });

    // Keyboard shortcuts
    document.addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "o") {
        e.preventDefault();
        browse();
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "l") {
        e.preventDefault();
        setLogOpen(!state.logOpen);
      } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        if (state.result) {
          e.preventDefault();
          saveOutput();
        }
      }
    });

    // Responsive canvas re-fit on window resize
    let resizeTimer = null;
    window.addEventListener("resize", () => {
      if (!state.beforePdf || state.zoom !== "fit") return;
      clearTimeout(resizeTimer);
      resizeTimer = setTimeout(renderCurrentView, 140);
    });

    setupSplitSlider();
    setupDragDrop();
  });
})();
