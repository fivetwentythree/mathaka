const dot = document.getElementById("dot");
const hostStatus = document.getElementById("host-status");
const enabledEl = document.getElementById("enabled");
const errorBox = document.getElementById("error-box");
const lastChatEl = document.getElementById("last-chat");
const lastTurnsEl = document.getElementById("last-turns");
const lastTimeEl = document.getElementById("last-time");
const syncBtn = document.getElementById("sync-btn");

function showError(msg, hint) {
  if (!msg) {
    errorBox.style.display = "none";
    errorBox.textContent = "";
    return;
  }
  errorBox.style.display = "block";
  errorBox.textContent = msg;
  if (hint) {
    const code = document.createElement("code");
    code.textContent = hint;
    errorBox.appendChild(code);
  }
}

async function refreshState() {
  const data = await chrome.storage.local.get({
    enabled: true,
    lastChatTitle: null,
    lastTurnCount: null,
    lastSyncAt: null,
    lastError: null,
  });
  enabledEl.checked = Boolean(data.enabled);
  lastChatEl.textContent = data.lastChatTitle || "—";
  lastTurnsEl.textContent = data.lastTurnCount != null ? String(data.lastTurnCount) : "—";
  lastTimeEl.textContent = data.lastSyncAt
    ? new Date(data.lastSyncAt).toLocaleTimeString()
    : "—";
  if (data.lastError) {
    showError(data.lastError);
  }
}

function checkHost() {
  chrome.runtime.sendMessage({ type: "ping_host" }, (resp) => {
    if (chrome.runtime.lastError || !resp || !resp.ok) {
      dot.className = "dot err";
      hostStatus.textContent = "Host not connected";
      const err = chrome.runtime.lastError?.message || resp?.error || "Native host missing";
      const extId = chrome.runtime.id || "";
      showError(err, `mathaka browser install-host --browser brave --extension-id ${extId}`);
      return;
    }
    dot.className = "dot ok";
    hostStatus.textContent = `Connected (v${resp.version || "?"})`;
    showError(null);
  });
}

enabledEl.addEventListener("change", async () => {
  await chrome.storage.local.set({ enabled: enabledEl.checked });
});

syncBtn.addEventListener("click", async () => {
  syncBtn.disabled = true;
  syncBtn.textContent = "Syncing…";
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (!tab || !tab.id || !tab.url || !tab.url.startsWith("https://gemini.google.com/")) {
      showError("Open a gemini.google.com chat tab first.");
      return;
    }
    chrome.tabs.sendMessage(tab.id, { type: "force_sync_tab" }, async (resp) => {
      if (chrome.runtime.lastError) {
        showError("Reload the Gemini tab once after loading the extension.");
      } else if (!resp || !resp.ok) {
        showError(resp?.error || `Skipped: ${resp?.skipped || "no chat detected"}`);
      } else {
        showError(null);
      }
      await refreshState();
      syncBtn.disabled = false;
      syncBtn.textContent = "Sync this Gemini tab now";
    });
    return;
  } finally {
    setTimeout(() => {
      syncBtn.disabled = false;
      syncBtn.textContent = "Sync this Gemini tab now";
    }, 3000);
  }
});

refreshState();
checkHost();
