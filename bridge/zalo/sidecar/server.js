// Zalo sidecar: wraps zca-js and exposes it on 127.0.0.1 for the Go bridge.
// Routes:
//   GET  /status            login state
//   GET  /qr.png            current QR PNG (when qr_pending)
//   POST /login/qr          start QR login (poll /status for qr_image / qr_path)
//   POST /logout            drop session and saved credentials
//   GET  /events            server-sent events: incoming messages
//   POST /send              {threadId, is_group, text} -> send text
//   GET  /user/:id          display name lookup
//   GET  /friends           friend list
//   GET  /groups            group list
import crypto from "node:crypto";
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { Zalo, ThreadType, LoginQRCallbackEventType } from "zca-js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PORT = Number(process.env.ZALO_SIDECAR_PORT || 29341);
const STATE_DIR = process.env.ZALO_SIDECAR_STATE || path.join(__dirname, "..", "state");
const CREDS_FILE = path.join(STATE_DIR, "credentials.json");
const QR_FILE = path.join(STATE_DIR, "qr.png");
const TOKEN_FILE = process.env.ZALO_SIDECAR_TOKEN_FILE || path.join(STATE_DIR, "sidecar.token");
const MAX_BODY_BYTES = 1024 * 1024;
const ALLOWED_HOSTS = new Set([`127.0.0.1:${PORT}`, `localhost:${PORT}`, `[::1]:${PORT}`]);

function loadOrCreateToken() {
  const envToken = (process.env.ZALO_SIDECAR_TOKEN || "").trim();
  if (envToken) return envToken;
  fs.mkdirSync(STATE_DIR, { recursive: true, mode: 0o700 });
  try {
    const existing = fs.readFileSync(TOKEN_FILE, "utf8").trim();
    if (existing) {
      try { fs.chmodSync(TOKEN_FILE, 0o600); } catch {}
      return existing;
    }
  } catch {}
  const token = crypto.randomBytes(32).toString("hex");
  fs.writeFileSync(TOKEN_FILE, `${token}\n`, { mode: 0o600 });
  return token;
}

const AUTH_TOKEN_BUF = Buffer.from(loadOrCreateToken(), "utf8");

function isAuthorized(req) {
  const hdr = req.headers.authorization;
  if (typeof hdr !== "string" || !hdr.startsWith("Bearer ")) return false;
  const provided = Buffer.from(hdr.slice("Bearer ".length), "utf8");
  if (provided.length !== AUTH_TOKEN_BUF.length) return false;
  return crypto.timingSafeEqual(provided, AUTH_TOKEN_BUF);
}

let api = null;
let loginInFlight = false;
let loginState = {
  state: "logged_out",
  qr_image: null,
  qr_code: null,
  qr_path: null,
  scanned_by: null,
  own_id: null,
  error: null,
};
const sseClients = new Set();

function broadcast(event, data) {
  const line = `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`;
  for (const res of sseClients) res.write(line);
}

function saveCreds(creds) {
  fs.mkdirSync(STATE_DIR, { recursive: true, mode: 0o700 });
  fs.writeFileSync(CREDS_FILE, JSON.stringify(creds), { mode: 0o600 });
}

function loadCreds() {
  try {
    return JSON.parse(fs.readFileSync(CREDS_FILE, "utf8"));
  } catch {
    return null;
  }
}

function attach(newApi) {
  api = newApi;
  loginInFlight = false;
  try { fs.unlinkSync(QR_FILE); } catch {}
  loginState = {
    state: "logged_in",
    qr_image: null,
    qr_code: null,
    qr_path: null,
    scanned_by: null,
    own_id: String(api.getOwnId()),
    error: null,
  };
  const l = api.listener;
  l.on("message", (msg) => {
    broadcast("message", {
      thread_id: String(msg.threadId),
      is_group: msg.type === ThreadType.Group,
      is_self: Boolean(msg.isSelf),
      sender_id: String(msg.data.uidFrom ?? ""),
      msg_id: msg.data.msgId != null ? String(msg.data.msgId) : "",
      cli_msg_id: msg.data.cliMsgId != null ? String(msg.data.cliMsgId) : "",
      ts: msg.data.ts != null ? String(msg.data.ts) : "",
      display_name: msg.data.dName ?? "",
      msg_type: msg.data.msgType ?? "",
      content: typeof msg.data.content === "string" ? msg.data.content : null,
    });
  });
  l.on("disconnected", (code, reason) => broadcast("disconnected", { code, reason }));
  l.on("closed", (code, reason) => {
    loginState = {
      state: "logged_out",
      qr_image: null,
      qr_code: null,
      qr_path: null,
      scanned_by: null,
      own_id: null,
      error: `closed: ${reason}`,
    };
    broadcast("closed", { code, reason });
  });
  l.on("error", (err) => broadcast("error", { message: String(err) }));
  l.start({ retryOnClose: true });
}

async function restore() {
  const creds = loadCreds();
  if (!creds) return;
  try {
    const zalo = new Zalo({ selfListen: true, checkUpdate: false, logging: false });
    attach(await zalo.login(creds));
    console.log("restored saved Zalo session:", loginState.own_id);
  } catch (err) {
    loginState = {
      state: "logged_out",
      qr_image: null,
      qr_code: null,
      qr_path: null,
      scanned_by: null,
      own_id: null,
      error: String(err),
    };
    console.error("restore failed:", String(err));
  }
}

async function startQR() {
  if (loginInFlight) return;
  loginInFlight = true;
  fs.mkdirSync(STATE_DIR, { recursive: true, mode: 0o700 });
  loginState = {
    state: "qr_pending",
    qr_image: null,
    qr_code: null,
    qr_path: null,
    scanned_by: null,
    own_id: null,
    error: null,
  };
  const zalo = new Zalo({ selfListen: true, checkUpdate: false, logging: false });
  zalo
    .loginQR({ qrPath: QR_FILE }, async (ev) => {
      switch (ev.type) {
        case LoginQRCallbackEventType.QRCodeGenerated:
          try {
            await ev.actions.saveToFile(QR_FILE);
          } catch (e) {
            console.error("failed to save QR file:", String(e));
          }
          loginState = {
            state: "qr_pending",
            qr_image: ev.data.image,
            qr_code: ev.data.code,
            qr_path: QR_FILE,
            scanned_by: null,
            own_id: null,
            error: null,
          };
          console.log("QR generated:", QR_FILE);
          break;
        case LoginQRCallbackEventType.QRCodeScanned:
          loginState = {
            ...loginState,
            state: "qr_scanned",
            scanned_by: ev.data?.display_name ?? null,
          };
          console.log("QR scanned by:", ev.data?.display_name ?? "unknown");
          break;
        case LoginQRCallbackEventType.QRCodeExpired:
          loginState = {
            ...loginState,
            state: "qr_pending",
            qr_image: null,
            qr_code: null,
            error: "QR expired, regenerating",
          };
          ev.actions.retry();
          break;
        case LoginQRCallbackEventType.QRCodeDeclined:
          loginInFlight = false;
          loginState = {
            state: "logged_out",
            qr_image: null,
            qr_code: null,
            qr_path: null,
            scanned_by: null,
            own_id: null,
            error: "login declined on phone",
          };
          break;
        case LoginQRCallbackEventType.GotLoginInfo:
          saveCreds({ cookie: ev.data.cookie, imei: ev.data.imei, userAgent: ev.data.userAgent });
          break;
      }
    })
    .then((newApi) => {
      attach(newApi);
      console.log("Zalo logged in:", loginState.own_id);
    })
    .catch((err) => {
      loginInFlight = false;
      loginState = {
        state: "logged_out",
        qr_image: null,
        qr_code: null,
        qr_path: null,
        scanned_by: null,
        own_id: null,
        error: String(err),
      };
      console.error("QR login failed:", String(err));
    });
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    let settled = false;
    req.on("data", (c) => {
      if (settled) return;
      total += c.length;
      if (total > MAX_BODY_BYTES) {
        settled = true;
        const err = new Error("request body too large");
        err.statusCode = 413;
        req.destroy();
        return reject(err);
      }
      chunks.push(c);
    });
    req.on("end", () => {
      if (settled) return;
      settled = true;
      try {
        const data = Buffer.concat(chunks).toString("utf8");
        resolve(data ? JSON.parse(data) : {});
      } catch (e) {
        e.statusCode = 400;
        reject(e);
      }
    });
    req.on("error", (err) => {
      if (!settled) {
        settled = true;
        reject(err);
      }
    });
  });
}

function sendJSON(res, code, obj) {
  res.writeHead(code, { "Content-Type": "application/json" });
  res.end(JSON.stringify(obj));
}

const server = http.createServer(async (req, res) => {
  try {
    if (!ALLOWED_HOSTS.has(req.headers.host || "")) {
      return sendJSON(res, 403, { error: "forbidden host" });
    }
    if (!isAuthorized(req)) {
      res.writeHead(401, {
        "Content-Type": "application/json",
        "WWW-Authenticate": 'Bearer realm="zalo-sidecar"',
      });
      return res.end(JSON.stringify({ error: "unauthorized" }));
    }
    if (req.method === "GET" && req.url === "/status") {
      return sendJSON(res, 200, loginState);
    }
    if (req.method === "GET" && req.url === "/qr.png") {
      if (!loginState.qr_image) return sendJSON(res, 404, { error: "no active QR" });
      res.writeHead(200, { "Content-Type": "image/png" });
      return res.end(Buffer.from(loginState.qr_image, "base64"));
    }
    if (req.method === "POST" && req.url === "/login/qr") {
      if (api) return sendJSON(res, 409, { error: "already logged in" });
      startQR();
      return sendJSON(res, 202, { state: "qr_pending" });
    }
    if (req.method === "POST" && req.url === "/logout") {
      if (api) api.listener.stop();
      api = null;
      loginInFlight = false;
      try { fs.unlinkSync(CREDS_FILE); } catch {}
      try { fs.unlinkSync(QR_FILE); } catch {}
      loginState = {
        state: "logged_out",
        qr_image: null,
        qr_code: null,
        qr_path: null,
        scanned_by: null,
        own_id: null,
        error: null,
      };
      return sendJSON(res, 200, loginState);
    }
    if (req.method === "GET" && req.url === "/events") {
      res.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-cache", Connection: "keep-alive" });
      res.write(": connected\n\n");
      sseClients.add(res);
      req.on("close", () => sseClients.delete(res));
      return;
    }
    if (req.method === "GET" && req.url.startsWith("/user/")) {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const uid = decodeURIComponent(req.url.slice("/user/".length));
      const info = await api.getUserInfo(uid);
      const profiles = info.changed_profiles ?? {};
      const p = profiles[uid] ?? profiles[`${uid}_0`] ?? Object.values(profiles)[0] ?? null;
      return sendJSON(res, 200, {
        id: uid,
        display_name: p?.displayName ?? p?.display_name ?? p?.zaloName ?? null,
        avatar: p?.avatar ?? null,
      });
    }
    if (req.method === "GET" && req.url === "/friends") {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const friends = await api.getAllFriends();
      return sendJSON(res, 200, friends);
    }
    if (req.method === "GET" && req.url === "/groups") {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const groups = await api.getAllGroups();
      return sendJSON(res, 200, groups);
    }
    if (req.method === "GET" && req.url.startsWith("/group/")) {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const gid = decodeURIComponent(req.url.slice("/group/".length));
      const info = await api.getGroupInfo(gid);
      const g = info.gridInfoMap?.[gid] ?? Object.values(info.gridInfoMap ?? {})[0] ?? null;
      return sendJSON(res, 200, {
        id: gid,
        name: g?.name ?? null,
        total_member: g?.totalMember ?? null,
        avatar: g?.avt ?? g?.fullAvt ?? null,
      });
    }
    if (req.method === "GET" && req.url === "/groups/info") {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const all = await api.getAllGroups();
      const ids = Object.keys(all.gridVerMap ?? {});
      const out = [];
      for (let i = 0; i < ids.length; i += 20) {
        const chunk = ids.slice(i, i + 20);
        const info = await api.getGroupInfo(chunk);
        for (const [id, g] of Object.entries(info.gridInfoMap ?? {})) {
          out.push({ id, name: g.name ?? "", total_member: g.totalMember ?? 0 });
        }
      }
      return sendJSON(res, 200, out);
    }
    if (req.method === "POST" && req.url === "/send") {
      if (!api) return sendJSON(res, 409, { error: "not logged in" });
      const body = await readBody(req);
      if (!body.threadId || typeof body.text !== "string") {
        return sendJSON(res, 400, { error: "threadId and text required" });
      }
      const type = body.is_group ? ThreadType.Group : ThreadType.User;
      const out = await api.sendMessage(body.text, String(body.threadId), type);
      const msgId = out.message?.msgId != null ? String(out.message.msgId) : null;
      return sendJSON(res, 200, { msg_id: msgId });
    }
    sendJSON(res, 404, { error: "not found" });
  } catch (err) {
    const code = Number.isInteger(err?.statusCode) ? err.statusCode : 500;
    sendJSON(res, code, { error: String(err) });
  }
});

server.listen(PORT, "127.0.0.1", () => {
  console.log(`zalo sidecar on 127.0.0.1:${PORT}`);
  restore();
});
