// SPDX-License-Identifier: AGPL-3.0-only
import assert from "node:assert/strict";
import { once } from "node:events";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { albumId, fixture, track } from "./server.mjs";

const require = createRequire(import.meta.url);
const desktop = dirname(dirname(fileURLToPath(import.meta.url)));
const binary = process.argv.slice(2).find((arg) => !arg.startsWith("--"));
const executable = binary ? resolve(binary) : require("electron");
const portable = process.argv.includes("--portable");
const root = await mkdtemp(join(tmpdir(), "caimack-smoke-"));
const profile = portable
  ? join(dirname(executable), "Caimack Data")
  : binary
    ? join(root, "Caimack")
    : join(root, "development");
const server = await fixture({ trackCount: 51, isAdmin: true });
let electron;
let socket;
let logs = "";
let messages = [];

async function until(check, label, milliseconds = 15000) {
  const deadline = Date.now() + milliseconds;
  while (Date.now() < deadline) {
    try {
      const result = await check();
      if (result) return result;
    } catch {}
    if (electron && electron.exitCode !== null)
      throw new Error("Electron exited during " + label);
    await sleep(80);
  }
  throw new Error("Timed out during " + label);
}

let sequence = 1;
function command(method, params) {
  const id = sequence++;
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(
      () => reject(new Error("Chromium call timed out " + method)),
      5000,
    );
    const handler = ({ data }) => {
      const message = JSON.parse(data);
      if (message.id !== id) return;
      clearTimeout(timeout);
      socket.removeEventListener("message", handler);
      if (message.error) reject(new Error(message.error.message));
      else resolve(message.result);
    };
    socket.addEventListener("message", handler);
    socket.send(JSON.stringify({ id, method, params }));
  });
}

async function evaluate(expression) {
  const result = await command("Runtime.evaluate", {
    expression,
    awaitPromise: true,
    userGesture: true,
    returnByValue: true,
  });
  if (result.exceptionDetails)
    throw new Error(
      result.exceptionDetails.exception?.description ??
        result.exceptionDetails.text,
    );
  return result.result.value;
}

async function start() {
  await rm(join(profile, "DevToolsActivePort"), { force: true });
  logs = "";
  messages = [];
  const env = {
    ...process.env,
    XDG_CONFIG_HOME: root,
    APPDATA: root,
    CAIMACK_DESKTOP_TEST_PROFILE: profile,
    APPIMAGE_EXTRACT_AND_RUN: "1",
  };
  delete env.ELECTRON_RUN_AS_NODE;
  electron = spawn(
    executable,
    [
      ...(binary ? [] : [desktop]),
      "--remote-debugging-port=0",
      "--lang=en-US",
      ...(process.platform === "linux" ? ["--ozone-platform=headless"] : []),
    ],
    { env, stdio: ["ignore", "pipe", "pipe"] },
  );
  electron.stdout.on("data", (data) => {
    logs += data;
  });
  electron.stderr.on("data", (data) => {
    logs += data;
  });
  electron.on("error", (error) => {
    logs += error.message;
  });
  const debuggerUrl = await until(async () => {
    const [port] = (
      await readFile(join(profile, "DevToolsActivePort"), "utf8")
    ).split("\n");
    const pages = await (
      await fetch("http://127.0.0.1:" + port + "/json/list")
    ).json();
    return pages.find((page) =>
      page.url.startsWith("https://caimack.desktop.invalid"),
    )?.webSocketDebuggerUrl;
  }, "waiting for Chromium");
  socket = new WebSocket(debuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", reject, { once: true });
  });
  socket.addEventListener("message", ({ data }) => {
    const event = JSON.parse(data);
    if (event.method === "Runtime.exceptionThrown")
      messages.push(event.params.exceptionDetails.exception?.description);
  });
  await command("Runtime.enable");
}

async function stop() {
  const running = electron;
  if (running?.exitCode === null) {
    try {
      await command("Browser.close");
    } catch {}
    await Promise.race([once(running, "exit"), sleep(2000)]);
    if (running.exitCode === null) running.kill();
  }
  socket?.close();
  electron = null;
}

async function request(path, body) {
  const encoded = JSON.stringify(path);
  return evaluate(
    `fetch(${encoded}, ${
      body === undefined
        ? "undefined"
        : JSON.stringify({
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
          })
    }).then(async r => ({ status: r.status, body: await r.json() }))`,
  );
}

async function find(selector) {
  const element = `document.querySelector(${JSON.stringify(selector)})`;
  await until(() => evaluate(`!!${element}`), selector);
  return element;
}

async function click(selector) {
  await evaluate(`${await find(selector)}.click()`);
}

async function chooseFile(selector, name) {
  const file = join(root, name);
  await writeFile(file, server.state.wave);
  const input = await find(selector);
  const { result } = await command("Runtime.evaluate", { expression: input });
  await command("DOM.setFileInputFiles", {
    files: [file],
    objectId: result.objectId,
  });
}

async function checkNavigationAndSettings() {
  await evaluate(`(() => {
    const main = document.querySelector('#content');
    main.scrollTop = 150;
    document.querySelector('aside a[href="/settings"]').click();
  })()`);
  await click('a[href="/settings?tab=experimental"]');
  await click('.settings-options [value="on"]');
  await find(".new-year-garland-swag");
  await click('.settings-options [value="off"]');
  await until(
    () => evaluate("!document.documentElement.dataset.newYear"),
    "winter effects off",
  );
  await click('a[href="/settings?tab=music"]');
  await find(`main a[href="${server.origin}/settings?tab=music"]`);
  assert.ok(!server.state.routes.includes("/api/music/browser"));
  const needsBrowser = `document.querySelector("#music-source-vk").closest("li").innerText.includes("Connect a browser")`;
  assert.ok(await evaluate(needsBrowser));
  server.state.vkStatus = "ready";
  await evaluate("window.dispatchEvent(new Event('focus'))");
  await until(
    () => evaluate("!" + needsBrowser),
    "VK status after returning from the browser",
  );
  await command("Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "ArrowLeft",
    modifiers: 1,
  });
  await until(
    () =>
      evaluate(
        "location.pathname === '/' && document.querySelector('#content').scrollTop === 150",
      ),
    "back to the previous home scroll position",
  );
  await command("Input.dispatchKeyEvent", {
    type: "keyDown",
    key: "ArrowRight",
    modifiers: 1,
  });
  await find("#music-source-vk");
  await click('aside a[href="/admin"]');
  await click('button[aria-controls="admin-invitations"]');
  await click("#admin-invitations button");
  const invite = await find("#admin-invitations input[readonly]");
  assert.equal(
    await evaluate(`${invite}.value`),
    server.origin + "/invite/fixture-invite",
  );
  await click('aside a[href="/upload"]');
  await chooseFile("main input[type=file][accept]", "check.mp3");
  await until(() => server.state.probe, "upload check");
  assert.equal(
    server.state.probe.contentHash,
    createHash("sha256").update(server.state.wave).digest("hex"),
  );
}

async function checkMap() {
  const simulateNoWebGL = process.argv.includes("--simulate-no-webgl");
  if (simulateNoWebGL) {
    // Electron may still supply a software WebGL context when GPU flags are set.
    await evaluate(`(() => {
      const canvas = HTMLCanvasElement.prototype;
      const original = canvas.getContext;
      canvas.getContext = function(type, ...args) {
        return type === "webgl2" ? null : original.call(this, type, ...args);
      };
      window.restoreCanvas = () => { canvas.getContext = original; };
    })()`);
  }
  const webgl = await evaluate(
    "!!document.createElement('canvas').getContext('webgl2')",
  );
  if (simulateNoWebGL) assert.equal(webgl, false);
  await click('aside a[href="/map"]');
  if (webgl) {
    await find(".galaxy-map-surface canvas");
    assert.equal(server.state.projection, "3d");
    await click('button[aria-label="Switch to the 2D map"]');
  }
  await find(".map-stage .library-map-surface:not(.galaxy-map-surface) canvas");
  assert.equal(server.state.projection, "2d");
  assert.equal(
    await evaluate(
      `!!document.querySelector('button[aria-label="Switch to the 3D galaxy"]')`,
    ),
    webgl,
  );
  if (simulateNoWebGL)
    await evaluate("window.restoreCanvas(); delete window.restoreCanvas");
  await click('.map-tools button[aria-label="Full screen"]');
  await until(() => evaluate("!!document.fullscreenElement"), "fullscreen map");
  await click('.map-tools button[aria-label="Exit full screen"]');
  await until(
    () => evaluate("!document.fullscreenElement"),
    "exit fullscreen map",
  );
  console.log(
    webgl
      ? "Switched from the 3D map to 2D."
      : "Opened the 2D map without WebGL.",
  );
}

async function checkAudiobooks() {
  const books = 'aside a[href="/audiobooks?view=catalog"]';
  await click(books);
  const upload = `[...document.querySelectorAll('main button')].find(button => button.textContent.trim() === 'Upload audiobook' && !button.disabled)`;
  await until(() => evaluate(`!!${upload}`), "audiobook upload action");
  await evaluate(`${upload}.click()`);
  const title = await find("input[name=title]");
  await evaluate(`${title}.focus()`);
  await command("Input.insertText", { text: "Test book" });
  await chooseFile("input[name=files]", "chapter.wav");
  await evaluate(`${title}.form.requestSubmit()`);
  await click(`main a[href="/audiobooks/${albumId}"]`);
  assert.equal(server.state.book.title, "Test book");
  await click('button[aria-label="Download for offline listening"]');
  await find('button[aria-label="Remove download"]');
  await click('button[aria-label="Delete audiobook"]');
  assert.ok(
    await evaluate(
      `${await find("[role=alertdialog]")}.innerText.includes("downloaded copy")`,
    ),
  );
  await click("[role=alertdialog] button:last-child");
  await until(() => server.state.book === null, "confirmed audiobook deletion");
  await until(
    () =>
      evaluate(
        "location.pathname === '/audiobooks' && !document.querySelector('#content').innerText.includes('Test book')",
      ),
    "removal from the book catalog and downloads",
  );
}

try {
  await start();
  await until(
    () => evaluate("!!document.querySelector('input[type=url]')"),
    "connection screen",
  );
  await evaluate("document.querySelector('input[type=url]').focus()");
  await command("Input.insertText", { text: server.origin });
  await evaluate("document.querySelector('input[type=checkbox]').click()");
  await evaluate("document.querySelector('form button').click()");
  await until(
    () => evaluate("!!document.querySelector('#username')"),
    "login screen",
  );
  await evaluate("document.querySelector('#username').focus()");
  await command("Input.insertText", { text: "tester" });
  await evaluate("document.querySelector('#password').focus()");
  await command("Input.insertText", { text: "test-password" });
  await evaluate("document.querySelector('form').requestSubmit()");
  await until(
    async () =>
      (await request("/desktop/status")).body.user?.username === "tester",
    "login",
  );
  await until(
    () => evaluate("!!document.querySelector('a[href=\"/downloads\"]')"),
    "downloads navigation",
  );
  const desktopViewport = {
    width: 1440,
    height: 900,
    deviceScaleFactor: 1,
    mobile: false,
  };
  await command("Emulation.setDeviceMetricsOverride", desktopViewport);
  const section = (title) => `[...document.querySelectorAll("#content h2")]
    .find(heading => heading.textContent === ${JSON.stringify(title)})?.closest("section")`;
  const popularSection = section("Most played tracks");
  const popularList = `${popularSection}?.querySelector("ol")`;
  const albums = section("Most played albums");
  const artists = section("Most played artists");
  await until(
    () =>
      evaluate(`${popularList}?.children.length === 10 &&
      ${albums}?.innerText.includes("Another Album") &&
      ${artists}?.innerText.includes("Another Artist")`),
    "popular tracks, albums and artists on Home",
  );
  await checkNavigationAndSettings();
  await click('aside a[href="/search"]');
  const categories = '[role="group"][aria-label="Result types"]';
  const categoryButtons = `[...document.querySelectorAll(${JSON.stringify(categories + " button")})]`;
  await until(
    () => evaluate(`${categoryButtons}.length === 6`),
    "search categories",
  );
  assert.deepEqual(
    await evaluate(`${categoryButtons}.map(button => button.textContent)`),
    ["All", "Tracks", "Albums", "Artists", "Playlists", "Genres"],
  );
  const genres = section("Browse by genre");
  await until(
    () =>
      evaluate(
        `${genres}?.innerText.includes("Rock") && ${albums}?.innerText.includes("Another Album")`,
      ),
    "genres and popular albums on Search",
  );
  assert.ok(
    await evaluate(
      `${genres}.querySelector('a[href="/search?tab=genres&id=rock"]') != null`,
    ),
  );
  assert.ok(
    await evaluate(
      `${albums}.querySelector('a[href="/albums/${albumId}"]') != null`,
    ),
  );
  await evaluate(
    `${categoryButtons}.find(button => button.textContent === "Tracks").click()`,
  );
  const pagination = '[aria-label="Pagination"]';
  const pageNumber = `document.querySelector(${JSON.stringify(pagination + " span")})?.textContent`;
  await until(
    () => evaluate(`${pageNumber} === "Page 1 of 2"`),
    "pagination in the Tracks tab",
  );
  // Keep the tab open while the server hides and restores the recording.
  await until(() => server.state.routes.includes("/api/sync/status"), "catalog revision");
  const firstTrack = 'document.querySelector("#content").innerText.includes("Offline Track")';
  await until(() => evaluate(firstTrack), "first track before removal");
  server.state.present = false;
  server.state.catalogRevision += "x";
  await until(() => evaluate(`!${firstTrack}`), "catalog removal without navigation", 25000);
  server.state.present = true;
  server.state.catalogRevision += "x";
  await until(() => evaluate(firstTrack), "catalog recovery without navigation", 25000);
  await command("Emulation.setDeviceMetricsOverride", {
    ...desktopViewport,
    width: 390,
  });
  const filterButton = `document.querySelector('.track-catalog button[title="Filters"]')`;
  await evaluate(`${filterButton}.click()`);
  assert.equal(
    await evaluate(`${filterButton}.getAttribute('aria-expanded')`),
    "true",
  );
  await evaluate(`${filterButton}.click()`);
  assert.equal(
    await evaluate(`${filterButton}.getAttribute('aria-expanded')`),
    "false",
  );
  await command("Emulation.setDeviceMetricsOverride", desktopViewport);
  await evaluate(
    `document.querySelector(${JSON.stringify(pagination + " button:last-child")}).click()`,
  );
  await until(
    () =>
      evaluate(
        `${pageNumber} === "Page 2 of 2" && document.querySelector("#content").textContent.includes("Catalog track 51")`,
      ),
    "second page of all tracks",
  );
  async function checkCatalogTab(name, content) {
    await evaluate(
      `${categoryButtons}.find(button => button.textContent === ${JSON.stringify(name)}).click()`,
    );
    await until(
      () =>
        evaluate(
          `document.querySelector("#content").innerText.includes(${JSON.stringify(content)})`,
        ),
      name + " catalog",
    );
  }
  const catalogTabs = [
    ["Albums", "Another Album"],
    ["Artists", "Another Artist"],
    ["Playlists", "Test Playlist"],
    ["Genres", "Rock"],
  ];
  for (const [name, content] of catalogTabs)
    await checkCatalogTab(name, content);
  await evaluate(
    `[...document.querySelectorAll("#content button.media-card")].find(button => button.textContent.includes("Rock")).click()`,
  );
  await until(
    () =>
      evaluate(
        `!!document.querySelector('#content .section-heading button[aria-label="Play"]') && document.querySelector("#content").innerText.includes("Offline Track")`,
      ),
    "playback in the selected genre heading",
  );
  await evaluate(
    `${categoryButtons}.find(button => button.textContent === "All").click()`,
  );
  await evaluate(
    `document.querySelector('#content input[type="search"]').focus()`,
  );
  await command("Input.insertText", { text: "test" });
  await until(
    () =>
      evaluate(
        `document.querySelector("#content").innerText.includes("Top result") && document.querySelector("#content").innerText.includes("Another Artist")`,
      ),
    "combined search results",
  );
  await evaluate(
    `${categoryButtons}.find(button => button.textContent === "Tracks").click()`,
  );
  await until(
    () => evaluate(`new URL(location.href).searchParams.get("q") === "test"`),
    "query in Tracks",
  );
  await evaluate(
    `${categoryButtons}.find(button => button.textContent === "Playlists").click()`,
  );
  assert.ok(
    await evaluate(`(() => {
    const params = new URL(location.href).searchParams;
    return params.get("tab") === "playlists" && params.get("q") === "test";
  })()`),
  );
  server.state.recommendationsEnabled = true;
  server.state.audiobooks = true;
  await evaluate(`localStorage.setItem("music-streaming.yandexMusic.token", "fixture-only");
    history.replaceState(null, "", "/search?tab=tracks&q=test");
    setTimeout(() => location.reload(), 20);`);
  await until(
    () =>
      evaluate(
        `document.querySelector("#content")?.innerText.includes("Another Yandex Track")`,
      ),
    "Yandex Music search results",
  );
  await evaluate(
    `localStorage.removeItem("music-streaming.yandexMusic.token");`,
  );
  assert.deepEqual(server.state.searchSources, ["yandex", "vk"]);
  await checkMap();
  await checkAudiobooks();
  await evaluate(`history.pushState(null, "", "/albums/${albumId}")`);
  await until(
    () =>
      evaluate(
        "!!document.querySelector('[data-collection-download=\"available\"]')",
      ),
    "album download action",
  );
  const transfer = Promise.withResolvers();
  server.state.streamGate = { release: transfer.promise, unknownSize: true };
  await evaluate(
    'document.querySelector("[data-collection-download]").click()',
  );
  await until(async () => {
    const download = (await request("/desktop/status")).body.downloads[0];
    return (
      download?.status === "running" &&
      download.bytes > 0 &&
      download.total === null
    );
  }, "streaming audio without a content length");
  await until(
    () =>
      evaluate(
        `!!document.querySelector('[data-collection-download="pending"]')`,
      ),
    "pending download without a known size",
  );
  transfer.resolve();
  await until(
    async () =>
      (await request("/desktop/status")).body.downloads[0]?.status ===
      "complete",
    "song download",
  );
  await until(
    () =>
      evaluate(
        "!!document.querySelector('[data-collection-download=\"complete\"]')",
      ),
    "completed album download",
  );
  await evaluate(
    'document.querySelector("[data-collection-download]").click()',
  );
  await until(
    () =>
      evaluate(
        "!!document.querySelector('[data-collection-download=\"available\"]')",
      ),
    "removing the first album download",
  );
  const knownTransfer = Promise.withResolvers();
  server.state.streamGate = { release: knownTransfer.promise };
  await evaluate(
    'document.querySelector("[data-collection-download]").click()',
  );
  await until(async () => {
    const download = (await request("/desktop/status")).body.downloads[0];
    return (
      download?.status === "running" &&
      download.bytes > 0 &&
      download.bytes < download.total
    );
  }, "partial download with a known size");
  knownTransfer.resolve();
  await until(
    () =>
      evaluate(
        "!!document.querySelector('[data-collection-download=\"complete\"]')",
      ),
    "completing the second album download",
  );
  const lyrics = await request("/api/tracks/" + track.id + "/lyrics");
  assert.equal(lyrics.body.plain, "hello");
  assert.deepEqual(messages, []);
  await stop();

  server.state.online = false;
  await start();
  await until(
    () => evaluate("!!document.querySelector('.app-shell aside')"),
    "offline restart",
  );
  await until(
    () =>
      evaluate(
        "document.querySelector('.daily-mix h2')?.textContent === 'Downloaded'",
      ),
    "downloaded music on the offline home page",
  );
  await until(
    () =>
      evaluate(
        "document.querySelector('.radio-start')?.getAttribute('aria-label') === 'My radio: Play radio'",
      ),
    "local radio on offline home",
  );
  const offline = (await request("/desktop/status")).body;
  assert.equal(offline.online, false);
  assert.ok(offline.localTracks[track.id]);
  const playing = () =>
    evaluate(`[...document.querySelectorAll('audio')].some(audio =>
    audio.dataset.trackId === "${track.id}" && !audio.paused && audio.currentTime > 0)`);
  for (const selector of [".radio-start", ".daily-mix-header button"]) {
    const click = () =>
      evaluate(`document.querySelector("${selector}").click()`);
    await click();
    await until(playing, "offline playback from " + selector);
    await click();
    await until(
      () =>
        evaluate(
          "[...document.querySelectorAll('audio')].every(a => a.paused)",
        ),
      "offline pause from " + selector,
    );
  }
  await until(
    () => evaluate("!!document.querySelector('.year-banner .year-archive a')"),
    "unsaved annual playlist after an offline restart",
  );
  await evaluate("document.querySelector('.year-archive a').click()");
  await until(
    () =>
      evaluate(`(() => {
      const rows = document.querySelectorAll("main [data-row]");
      return rows.length === 2 &&
        rows[0].textContent.includes("Catalog track 2") &&
        rows[0].classList.contains("opacity-55") && !!rows[0].querySelector("button:disabled") &&
        rows[1].textContent.includes("Offline Track") && !rows[1].classList.contains("opacity-55");
    })()`),
    "both annual playlist rows in order with only the missing track disabled",
  );
  const toggleMix = () =>
    evaluate("document.querySelector('.playlist-toolbar button').click()");
  await toggleMix();
  await until(playing, "playing a year mix with an unavailable first track");
  await toggleMix();
  await until(
    () =>
      evaluate("[...document.querySelectorAll('audio')].every(a => a.paused)"),
    "pausing the offline year mix",
  );
  await evaluate("document.querySelector('a[href=\"/downloads\"]').click()");
  await until(
    () =>
      evaluate(
        "document.querySelector('main h1')?.textContent === 'Downloads'",
      ),
    "downloads screen",
  );
  await evaluate(
    `[...document.querySelectorAll("main button")].find(button => button.textContent.trim() === ${JSON.stringify(track.title)}).click()`,
  );
  await until(playing, "offline audio decoder");
  assert.deepEqual(messages, []);
  console.log(
    "Electron opened the shared web library, downloaded audio, and played it after an offline restart.",
  );
} catch (reason) {
  if (socket?.readyState === WebSocket.OPEN) {
    const text = await evaluate(
      "[location.href,document.querySelector('#content')?.scrollTop,document.body?.innerText].join('\\n')",
    ).catch(() => "");
    console.error("Visible application text:", text);
  }
  console.error(logs, messages, reason);
  process.exitCode = 1;
} finally {
  await stop();
  await server.close();
  await rm(root, { recursive: true, force: true, maxRetries: 3 }).catch(
    () => {},
  );
}
