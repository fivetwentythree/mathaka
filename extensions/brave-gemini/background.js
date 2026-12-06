const NATIVE_HOST = "com.mathaka.browser";

function sendNative(payload) {
  return new Promise((resolve) => {
    try {
      chrome.runtime.sendNativeMessage(NATIVE_HOST, payload, (response) => {
        if (chrome.runtime.lastError) {
          resolve({
            ok: false,
            error: chrome.runtime.lastError.message || "Native host unavailable",
          });
          return;
        }
        resolve(response || { ok: false, error: "Empty response from native host" });
      });
    } catch (err) {
      resolve({ ok: false, error: String(err) });
    }
  });
}

async function getSettings() {
  const data = await chrome.storage.local.get({
    enabled: true,
    allowIncognito: false,
  });
  return data;
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg !== "object") return false;

  if (msg.type === "ping_host") {
    sendNative({ type: "ping" }).then(sendResponse);
    return true;
  }

  if (msg.type === "sync_chat") {
    (async () => {
      const settings = await getSettings();
      if (!settings.enabled && !msg.force) {
        sendResponse({ ok: false, skipped: "paused" });
        return;
      }
      if (sender?.tab?.incognito && !settings.allowIncognito && !msg.force) {
        sendResponse({ ok: false, skipped: "incognito" });
        return;
      }

      const resp = await sendNative({
        type: "sync_chat",
        source: "gemini",
        chat_id: msg.chat_id,
        title: msg.title || null,
        url: msg.url || null,
        turns: msg.turns || [],
        sync_now: true,
      });

      if (resp.ok) {
        await chrome.storage.local.set({
          lastSyncAt: Date.now(),
          lastChatId: msg.chat_id,
          lastChatTitle: msg.title || msg.chat_id,
          lastTurnCount: resp.total ?? (msg.turns ? msg.turns.length : 0),
          lastSyncedEvents: resp.synced_events ?? 0,
          lastError: resp.sync_error || null,
        });
      } else {
        await chrome.storage.local.set({
          lastError: resp.error || "Native messaging error",
        });
      }

      sendResponse(resp);
    })();
    return true;
  }

  return false;
});
