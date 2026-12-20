// surf bridge: relays surf CLI requests (via the `surf native-host` process) to chrome.debugger
// and chrome.tabs. Requests: {conn, id, method, params, tabId}. Replies: {conn, id, result|error}.
const HOST = 'com.surf.bridge';
// The open native port keeps this worker alive (Phase 0 receipt: 18 min on one host launch).
// The alarm only reconnects after the browser killed the worker anyway.
const RECONNECT_ALARM = 'surf-reconnect';
// A host that keeps failing (e.g. a second profile) would otherwise be respawned every second.
const RECONNECT_DELAY_MS = { first: 1000, max: 60000 };

let port = null;
let reconnectDelay = RECONNECT_DELAY_MS.first;
let reconnectTimer = null;
const attached = new Map();

function scheduleReconnect() {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, reconnectDelay);
  reconnectDelay = Math.min(reconnectDelay * 2, RECONNECT_DELAY_MS.max);
}

function connect() {
  if (port) return;
  clearTimeout(reconnectTimer);
  reconnectTimer = null;
  port = chrome.runtime.connectNative(HOST);
  port.onMessage.addListener(onRequest);
  port.onDisconnect.addListener(() => {
    const reason = chrome.runtime.lastError?.message ?? 'host exited';
    console.warn(`surf bridge: native host disconnected: ${reason}`);
    port = null;
    for (const tabId of attached.keys()) chrome.debugger.detach({ tabId }).catch(() => {});
    attached.clear();
    chrome.action.setBadgeText({ text: '!' });
    chrome.action.setTitle({ title: `surf bridge: disconnected (${reason})` });
    scheduleReconnect();
  });
}

function markHealthy() {
  if (reconnectDelay === RECONNECT_DELAY_MS.first) return;
  reconnectDelay = RECONNECT_DELAY_MS.first;
  chrome.action.setBadgeText({ text: '' });
  chrome.action.setTitle({ title: 'surf bridge: connected' });
}

function attach(tabId) {
  if (!attached.has(tabId)) {
    const pending = chrome.debugger.attach({ tabId }, '1.3');
    pending.catch(() => attached.delete(tabId));
    attached.set(tabId, pending);
  }
  return attached.get(tabId);
}

chrome.debugger.onDetach.addListener(({ tabId }, reason) => {
  attached.delete(tabId);
  if (reason === 'canceled_by_user') {
    console.warn(`surf bridge: debugger detached from tab ${tabId}: canceled_by_user`);
  }
});
chrome.tabs.onRemoved.addListener((tabId) => attached.delete(tabId));

function tabInfo(tab, focusedWindowId) {
  return {
    id: tab.id,
    windowId: tab.windowId,
    index: tab.index,
    url: tab.url ?? tab.pendingUrl ?? '',
    title: tab.title ?? '',
    active: tab.active && tab.windowId === focusedWindowId,
  };
}

async function focusedWindowId() {
  const win = await chrome.windows.getLastFocused({ windowTypes: ['normal'] }).catch(() => null);
  return win?.id;
}

// Tabs surf opens join one "surf" tab group in the focused window, like Claude in Chrome, so
// they sit next to the user's tabs instead of in a window of their own.
const GROUP_TITLE = 'surf';
let grouping = Promise.resolve();

function joinSurfGroup(tab) {
  // Serialized: two concurrent creates must not each start their own group.
  const run = grouping.then(async () => {
    const [group] = await chrome.tabGroups.query({ windowId: tab.windowId, title: GROUP_TITLE });
    if (group) {
      await chrome.tabs.group({ tabIds: [tab.id], groupId: group.id });
      return;
    }
    const groupId = await chrome.tabs.group({
      tabIds: [tab.id],
      createProperties: { windowId: tab.windowId },
    });
    await chrome.tabGroups.update(groupId, { title: GROUP_TITLE, color: 'cyan' });
  });
  grouping = run.catch(() => {});
  return run;
}

const OPS = {
  'surf.hello': async () => ({ version: chrome.runtime.getManifest().version }),
  'surf.tabs.list': async () => {
    const focused = await focusedWindowId();
    const tabs = await chrome.tabs.query({ windowType: 'normal' });
    tabs.sort((a, b) => a.windowId - b.windowId || a.index - b.index);
    return tabs.map((t) => tabInfo(t, focused));
  },
  'surf.tabs.create': async ({ url }) => {
    const windowId = await focusedWindowId();
    const props = { url: url || 'about:blank', active: false };
    if (windowId !== undefined) props.windowId = windowId;
    let tab = await chrome.tabs.create(props);
    // Grouping is cosmetic: a browser without tab groups still gets the tab.
    try {
      await joinSurfGroup(tab);
      tab = await chrome.tabs.get(tab.id);
    } catch (err) {
      console.warn(`surf bridge: could not group tab ${tab.id}: ${err?.message ?? err}`);
    }
    return tabInfo(tab, windowId);
  },
  'surf.tabs.close': async ({ tabId }) => {
    await chrome.tabs.remove(tabId);
    return {};
  },
  'surf.tabs.activate': async ({ tabId }) => {
    const tab = await chrome.tabs.update(tabId, { active: true });
    await chrome.windows.update(tab.windowId, { focused: true });
    return {};
  },
  'surf.tabs.update': async ({ tabId, url }) => {
    const tab = await chrome.tabs.update(tabId, { url });
    return tabInfo(tab, await focusedWindowId());
  },
};

async function handle({ method, params = {}, tabId }) {
  const op = OPS[method];
  if (op) return op(params);
  if (typeof tabId !== 'number') throw new Error(`CDP request ${method} has no tabId`);
  await attach(tabId);
  return chrome.debugger.sendCommand({ tabId }, method, params);
}

async function onRequest(req) {
  markHealthy();
  const reply = { conn: req.conn, id: req.id };
  try {
    reply.result = (await handle(req)) ?? {};
  } catch (err) {
    reply.error = { message: String(err?.message ?? err) };
  }
  port?.postMessage(reply);
}

chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: 1 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === RECONNECT_ALARM) connect();
});
// Debugger sessions outlive a killed worker, but `attached` does not; a fresh attach would then
// fail with "Another debugger is already attached". Detaching ours first lets attach() start clean.
// detach() rejects for tabs another client holds, so those are left alone.
async function detachLeftovers() {
  const targets = await chrome.debugger.getTargets();
  await Promise.all(
    targets
      .filter((t) => t.attached && typeof t.tabId === 'number')
      .map((t) => chrome.debugger.detach({ tabId: t.tabId }).catch(() => {})),
  );
}

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
detachLeftovers().finally(connect);
