(() => {
  const DEBOUNCE_MS = 1500;
  const STREAM_RETRY_MS = 1200;
  const URL_CHECK_MS = 1000;

  let debounceTimer = null;
  let lastUrl = location.href;
  let lastDigestByChat = new Map();

  function extractChatId(href) {
    try {
      const u = new URL(href);
      const parts = u.pathname.split("/").filter(Boolean);
      // Matches /app/<id>, /u/0/app/<id>, /gem/<gem>/<id>, /u/0/gem/<gem>/<id>, /share/<id>
      const appIdx = parts.indexOf("app");
      if (appIdx !== -1 && parts[appIdx + 1]) {
        return sanitizeId(parts[appIdx + 1]);
      }
      const gemIdx = parts.indexOf("gem");
      if (gemIdx !== -1 && parts[gemIdx + 2]) {
        return sanitizeId(`gem_${parts[gemIdx + 1]}_${parts[gemIdx + 2]}`);
      }
      const shareIdx = parts.indexOf("share");
      if (shareIdx !== -1 && parts[shareIdx + 1]) {
        return sanitizeId(`share_${parts[shareIdx + 1]}`);
      }
    } catch {
      return null;
    }
    return null;
  }

  function sanitizeId(raw) {
    const clean = String(raw || "").replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 128);
    return clean.length > 0 ? clean : null;
  }

  function isStreaming() {
    if (document.querySelector('button[aria-label*="Stop" i], button[mattooltip*="Stop" i]')) {
      return true;
    }
    if (document.querySelector('model-response[aria-busy="true"], .response-streaming, .thinking-indicator')) {
      return true;
    }
    return false;
  }

  function cleanNodeText(root, extraDropSelectors = []) {
    if (!root) return "";
    const clone = root.cloneNode(true);
    const drop = [
      "button",
      "mat-icon",
      "svg",
      "script",
      "style",
      ".cdk-visually-hidden",
      ".sr-only",
      '[aria-hidden="true"]',
      ".code-block-decoration button",
      ".response-footer",
      ".action-bar",
      "message-actions",
      "tts-control",
      "feedback-buttons",
      "source-footnote",
      ...extraDropSelectors,
    ];
    for (const sel of drop) {
      for (const el of clone.querySelectorAll(sel)) {
        el.remove();
      }
    }
    const raw = (clone.innerText || clone.textContent || "").replace(/\r\n/g, "\n");
    return raw
      .split("\n")
      .map((line) => line.replace(/[ \t]+$/g, ""))
      .join("\n")
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  function extractUserText(el) {
    const target =
      el.querySelector(".query-text") ||
      el.querySelector('[data-test-id="user-query"]') ||
      el.querySelector("user-query-content") ||
      el;
    return cleanNodeText(target, [".edit-button", ".query-actions"]);
  }

  function extractModelText(el) {
    const markdown =
      el.querySelector("message-content .markdown") ||
      el.querySelector(".model-response-text .markdown") ||
      el.querySelector("message-content") ||
      el.querySelector(".markdown-main-panel") ||
      el.querySelector(".response-content") ||
      el;
    return cleanNodeText(markdown, [
      "model-thoughts",
      ".thoughts-header",
      ".thought-container",
      ".bard-avatar",
      ".response-container-header",
      ".response-container-footer",
    ]);
  }

  function extractTurns() {
    const turns = [];
    const primary = document.querySelectorAll("user-query, model-response");
    if (primary.length > 0) {
      for (const el of primary) {
        const tag = el.tagName.toLowerCase();
        if (tag === "user-query") {
          const content = extractUserText(el);
          if (content) turns.push({ role: "user", content });
        } else if (tag === "model-response") {
          const content = extractModelText(el);
          if (content) turns.push({ role: "assistant", content });
        }
      }
      return turns;
    }

    // Fallback if Gemini changes custom element names
    const fallback = document.querySelectorAll("[data-message-author-role]");
    for (const el of fallback) {
      const r = (el.getAttribute("data-message-author-role") || "").toLowerCase();
      const role = r === "user" ? "user" : r === "model" || r === "assistant" ? "assistant" : null;
      if (!role) continue;
      const content = cleanNodeText(el);
      if (content) turns.push({ role, content });
    }
    return turns;
  }

  function extractTitle() {
    const active = document.querySelector(
      'a.selected .conversation-title, .conversation.selected .conversation-title, [aria-current="page"] .conversation-title'
    );
    const activeText = active?.textContent?.trim();
    if (activeText) return activeText;

    const docTitle = (document.title || "")
      .replace(/\s*[-–|]\s*Google Gemini\s*$/i, "")
      .replace(/\s*[-–|]\s*Gemini\s*$/i, "")
      .trim();
    if (docTitle && !/^google gemini$/i.test(docTitle) && !/^gemini$/i.test(docTitle)) {
      return docTitle;
    }
    return null;
  }

  function hashTurns(title, turns) {
    // Fast FNV-1a digest for change detection inside the tab.
    const s = `${title || ""}\u0000` + turns.map((t) => `${t.role}\u0001${t.content}`).join("\u0002");
    let h = 2166136261;
    for (let i = 0; i < s.length; i++) {
      h ^= s.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return `${turns.length}:${h >>> 0}`;
  }

  function syncNow(force = false) {
    const chatId = extractChatId(location.href);
    if (!chatId) {
      return Promise.resolve({ ok: false, skipped: "no_chat_id" });
    }
    if (!force && isStreaming()) {
      scheduleSync(STREAM_RETRY_MS);
      return Promise.resolve({ ok: false, skipped: "streaming" });
    }

    const turns = extractTurns();
    if (turns.length === 0) {
      return Promise.resolve({ ok: false, skipped: "empty" });
    }

    const title = extractTitle();
    const digest = hashTurns(title, turns);
    if (!force && lastDigestByChat.get(chatId) === digest) {
      return Promise.resolve({ ok: true, skipped: "unchanged" });
    }

    const nowSec = Math.floor(Date.now() / 1000);
    const payload = {
      type: "sync_chat",
      chat_id: chatId,
      title,
      url: location.href,
      turns: turns.map((t) => ({ role: t.role, content: t.content, ts: nowSec })),
      force,
    };

    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(payload, (resp) => {
          if (chrome.runtime.lastError) {
            resolve({ ok: false, error: chrome.runtime.lastError.message });
            return;
          }
          if (resp && resp.ok) {
            lastDigestByChat.set(chatId, digest);
          }
          resolve(resp || { ok: false, error: "no_response" });
        });
      } catch (err) {
        resolve({ ok: false, error: String(err) });
      }
    });
  }

  function scheduleSync(delay = DEBOUNCE_MS) {
    if (debounceTimer) clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => {
      debounceTimer = null;
      syncNow(false);
    }, delay);
  }

  const observer = new MutationObserver(() => {
    scheduleSync(DEBOUNCE_MS);
  });

  observer.observe(document.documentElement, {
    childList: true,
    subtree: true,
    characterData: true,
  });

  // Catch SPA route transitions (e.g. /app -> /app/<chat_id> or switching sidebar chats).
  setInterval(() => {
    if (location.href !== lastUrl) {
      lastUrl = location.href;
      scheduleSync(800);
    }
  }, URL_CHECK_MS);

  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") {
      syncNow(false);
    }
  });

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (msg && msg.type === "force_sync_tab") {
      syncNow(true).then(sendResponse);
      return true;
    }
    return false;
  });

  // Initial pass after page settles.
  scheduleSync(1800);
})();
