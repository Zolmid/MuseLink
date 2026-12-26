"use strict";

const byId = id => document.getElementById(id);
const list = byId("list");
const template = byId("group");
const statusLabel = byId("status");
const retry = byId("retry");
const cursors = [null];
const pageSize = 24;
const counts = new Intl.NumberFormat(document.documentElement.lang);
let nextAfter = null;
let stop = () => {};

function statusText(state) {
  if (statusLabel.dataset.state === state) return;
  statusLabel.dataset.state = state;
  statusLabel.textContent = statusLabel.dataset[state];
  retry.hidden = state !== "error";
}

function groupCard({group_number: number, is_official: official}) {
  const card = template.content.firstElementChild.cloneNode(true);
  card.dataset.number = number;
  if (official) {
    const logo = new Image(48, 48);
    logo.alt = "";
    logo.src = "/brand.svg";
    card.querySelector(".face").replaceWith(logo);
  } else {
    card.dataset.tone = Number(number) % 4;
  }
  card.querySelector(".number").textContent = number;
  card.querySelector(".official").hidden = !official;

  // Only the validated group number goes into the instruction.
  const prompt = official ? template.dataset.officialInstruction : template.dataset.instruction;
  const instruction = prompt.replace("{number}", number);
  const button = card.querySelector("button");
  const manual = card.querySelector(".manual");
  function showManual(visible) {
    manual.hidden = !visible;
    if (visible) {
      const field = manual.querySelector("textarea");
      field.value = instruction;
      field.focus();
      field.select();
    }
  }
  if (typeof bindCopyButton === "function") {
    bindCopyButton(button, instruction, template.dataset.copied, showManual);
  } else {
    button.onclick = () => showManual(true);
  }
  return card;
}

function validIdentity({group_number: number, is_official: official = false}) {
  if (number === "MuseLink") return official === true;
  return official === false && typeof number === "string" && /^[1-9][0-9]{11}$/.test(number);
}

function validSnapshot(data, after) {
  if (!data || !Array.isArray(data.groups) || data.groups.length > pageSize) return false;
  let previous = after;
  for (const group of data.groups) {
    if (!group || !validIdentity(group) || (previous && group.group_number <= previous) ||
        typeof group.group_name !== "string" || typeof group.description !== "string" ||
        !Number.isSafeInteger(group.member_count) || !Number.isSafeInteger(group.active_count) ||
        group.active_count < 0 || group.active_count > group.member_count) return false;
    previous = group.group_number;
  }
  return data.next_after === null || (data.groups.length === pageSize && data.next_after === previous);
}

function updateText(card, selector, value) {
  const node = card.querySelector(selector);
  if (node.textContent !== value) node.textContent = value;
}

function descriptionFor({is_official, description}) {
  // The official profile stores English and Chinese on consecutive lines.
  if (!is_official) return description;
  const lines = description.split(/\r?\n/);
  if (lines.length !== 2 || !lines.every(Boolean)) return description;
  return document.documentElement.lang === "zh-CN" ? lines[1] : lines[0];
}

function render(data) {
  // Keep buttons and manual selections intact across repeated snapshots.
  const cards = new Map(Array.from(list.children, card => [card.dataset.number, card]));
  const numbers = new Set(data.groups.map(group => group.group_number));
  for (const [number, card] of cards) {
    if (!numbers.has(number)) card.remove();
  }
  data.groups.forEach((group, index) => {
    const card = cards.get(group.group_number) || groupCard(group);
    updateText(card, "h3", group.group_name);
    updateText(card, ".description", descriptionFor(group));
    updateText(card, ".members", counts.format(group.member_count));
    updateText(card, ".active", counts.format(group.active_count));
    if (list.children[index] !== card) list.insertBefore(card, list.children[index] || null);
  });
  nextAfter = data.next_after;
  byId("empty").hidden = data.groups.length !== 0;
  byId("pages").hidden = cursors.length === 1 && !nextAfter;
  byId("previous").disabled = cursors.length === 1;
  byId("next").disabled = !nextAfter;
  byId("page").textContent = counts.format(cursors.length);
}

function openPage() {
  stop();
  const after = cursors[cursors.length - 1];
  const query = after ? "?after=" + after : "";
  const wsUrl = new URL("/v1/plaza/live" + query, location.href);
  wsUrl.protocol = location.protocol === "https:" ? "wss:" : "ws:";
  let socket, request, watchdog, reconnect, poll;
  let closed = false;
  let delay = 1000;
  statusText("loading");

  async function refresh() {
    if (closed || request) return;
    const controller = new AbortController();
    request = controller;
    const timeout = setTimeout(() => controller.abort(), 10000);
    try {
      const response = await fetch("/v1/plaza" + query, { cache: "no-store", signal: controller.signal });
      if (!response.ok) throw new Error();
      const data = await response.json();
      if (closed || request !== controller) return;
      if (!validSnapshot(data, after)) throw new Error();
      render(data);
      statusText("refresh");
    } catch {
      if (!closed && request === controller) statusText("error");
    } finally {
      clearTimeout(timeout);
      if (request === controller) request = null;
    }
  }

  function fallback() {
    if (!poll) {
      refresh();
      poll = setInterval(refresh, 15000);
    }
    if (window.WebSocket) {
      reconnect = setTimeout(connect, delay);
      delay = Math.min(delay * 2, 30000);
    }
  }

  function connect() {
    let ws;
    try {
      ws = new WebSocket(wsUrl);
    } catch {
      fallback();
      return;
    }
    socket = ws;
    function disconnected() {
      if (closed || socket !== ws) return;
      socket = null;
      clearTimeout(watchdog);
      ws.close();
      fallback();
    }
    watchdog = setTimeout(disconnected, 5000);
    ws.onerror = ws.onclose = disconnected;
    ws.onmessage = event => {
      if (closed || socket !== ws) return;
      let data;
      try {
        data = JSON.parse(event.data);
      } catch {
        disconnected();
        return;
      }
      if (!validSnapshot(data, after)) return disconnected();
      // The server sends a snapshot at least once per minute, even when idle.
      clearTimeout(watchdog);
      watchdog = setTimeout(disconnected, 90000);
      delay = 1000;
      clearInterval(poll);
      poll = null;
      request?.abort();
      request = null;
      render(data);
      statusText("live");
    };
  }

  stop = () => {
    closed = true;
    clearTimeout(watchdog);
    clearTimeout(reconnect);
    clearInterval(poll);
    request?.abort();
    socket?.close();
  };
  connect();
}

function changePage() {
  nextAfter = null;
  list.replaceChildren();
  byId("empty").hidden = true;
  byId("pages").hidden = cursors.length === 1;
  byId("previous").disabled = cursors.length === 1;
  byId("next").disabled = true;
  byId("page").textContent = counts.format(cursors.length);
  openPage();
  byId("groups").scrollIntoView({ block: "start" });
}

byId("previous").onclick = () => {
  if (cursors.length > 1) {
    cursors.pop();
    changePage();
  }
};
byId("next").onclick = () => {
  if (nextAfter) {
    cursors.push(nextAfter);
    changePage();
  }
};
retry.onclick = openPage;
window.addEventListener("online", openPage);
window.addEventListener("pagehide", () => stop());
window.addEventListener("pageshow", event => {
  if (event.persisted) openPage();
});
openPage();
