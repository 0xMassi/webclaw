#!/usr/bin/env node

import {
  existsSync,
  mkdirSync,
  createWriteStream,
  readFileSync,
  renameSync,
  copyFileSync,
  rmSync,
  chmodSync,
} from "node:fs";
import { homedir, platform, arch } from "node:os";
import { join } from "node:path";
import { spawn, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import https from "node:https";

const REPO = "0xMassi/webclaw";
// Release the wrapper installs. Bump this (and the package version) on each
// core release, or override at runtime with WEBCLAW_MCP_VERSION.
const RELEASE_TAG = process.env.WEBCLAW_MCP_VERSION || "v0.7.10";

const IS_WINDOWS = platform() === "win32";
const BIN_NAME = IS_WINDOWS ? "webclaw-mcp.exe" : "webclaw-mcp";
const CACHE_ROOT =
  process.env.WEBCLAW_MCP_CACHE || join(homedir(), ".cache", "webclaw");
const CACHE_DIR = join(CACHE_ROOT, RELEASE_TAG);
const CACHED_BIN = join(CACHE_DIR, BIN_NAME);

function logErr(msg) {
  process.stderr.write(`[@webclaw/mcp] ${msg}\n`);
}

function target() {
  const map = {
    "darwin-arm64": "aarch64-apple-darwin",
    "darwin-x64": "x86_64-apple-darwin",
    "linux-x64": "x86_64-unknown-linux-gnu",
    "linux-arm64": "aarch64-unknown-linux-gnu",
    "win32-x64": "x86_64-pc-windows-msvc",
  };
  return map[`${platform()}-${arch()}`] || null;
}

// GET a URL to a Buffer, following redirects. Auth headers are dropped on
// redirect so a token never reaches the release CDN (its signed URLs reject it).
function getBuffer(url, headers = {}) {
  return new Promise((resolve, reject) => {
    https
      .get(
        url,
        { headers: { "User-Agent": "@webclaw/mcp", ...headers } },
        (res) => {
          if (
            res.statusCode >= 300 &&
            res.statusCode < 400 &&
            res.headers.location
          ) {
            res.resume();
            return getBuffer(res.headers.location).then(resolve, reject);
          }
          if (res.statusCode !== 200) {
            res.resume();
            return reject(new Error(`HTTP ${res.statusCode} for ${url}`));
          }
          const chunks = [];
          res.on("data", (c) => chunks.push(c));
          res.on("end", () => resolve(Buffer.concat(chunks)));
          res.on("error", reject);
        },
      )
      .on("error", reject);
  });
}

// Stream a URL to a file, following redirects.
function getFile(url, dest) {
  return new Promise((resolve, reject) => {
    https
      .get(url, { headers: { "User-Agent": "@webclaw/mcp" } }, (res) => {
        if (
          res.statusCode >= 300 &&
          res.statusCode < 400 &&
          res.headers.location
        ) {
          res.resume();
          return getFile(res.headers.location, dest).then(resolve, reject);
        }
        if (res.statusCode !== 200) {
          res.resume();
          return reject(new Error(`HTTP ${res.statusCode} for ${url}`));
        }
        const out = createWriteStream(dest);
        res.pipe(out);
        out.on("finish", () => out.close(() => resolve()));
        out.on("error", reject);
      })
      .on("error", reject);
  });
}

function sha256(path) {
  return createHash("sha256").update(readFileSync(path)).digest("hex");
}

function extract(archivePath, destDir) {
  if (IS_WINDOWS) {
    execFileSync(
      "powershell",
      [
        "-NoProfile",
        "-Command",
        `Expand-Archive -Path '${archivePath}' -DestinationPath '${destDir}' -Force`,
      ],
      { stdio: "ignore" },
    );
  } else {
    execFileSync("tar", ["xzf", archivePath, "-C", destDir], {
      stdio: "ignore",
    });
  }
}

function pinnedChecksums() {
  try {
    const sums = JSON.parse(
      readFileSync(new URL("./checksums.json", import.meta.url), "utf8"),
    );
    return sums.tag === RELEASE_TAG ? sums : null;
  } catch {
    return null;
  }
}

async function releaseSha256(base, assetName) {
  const apiHeaders = process.env.GITHUB_TOKEN
    ? { Authorization: `Bearer ${process.env.GITHUB_TOKEN}` }
    : {};
  let sums;
  try {
    sums = (await getBuffer(`${base}/SHA256SUMS`, apiHeaders)).toString("utf8");
  } catch (e) {
    throw new Error(`cannot verify ${assetName}: SHA256SUMS unavailable (${e.message})`);
  }
  const line = sums
    .split("\n")
    .find((l) => l.trim().split(/\s+/)[1] === assetName);
  if (!line) throw new Error(`cannot verify ${assetName}: not listed in SHA256SUMS`);
  return line.trim().split(/\s+/)[0];
}

function verify(path, expected, label) {
  const actual = sha256(path);
  if (actual !== expected) {
    rmSync(path, { force: true });
    throw new Error(`checksum mismatch for ${label}: expected ${expected}, got ${actual}`);
  }
}

async function ensureBinary() {
  const override = process.env.WEBCLAW_MCP_BIN;
  if (override) {
    if (!existsSync(override)) {
      throw new Error(`WEBCLAW_MCP_BIN points at a missing file: ${override}`);
    }
    return override;
  }

  const tgt = target();
  if (!tgt) {
    throw new Error(
      `unsupported platform ${platform()}-${arch()} — install the webclaw-mcp binary manually ` +
        `(https://github.com/${REPO}/releases) and set WEBCLAW_MCP_BIN`,
    );
  }
  const pinned = pinnedChecksums();
  const binarySha = pinned?.binaries?.[tgt];
  const otherRelease = !pinned && Boolean(process.env.WEBCLAW_MCP_VERSION);

  if (existsSync(CACHED_BIN)) {
    if (binarySha ? sha256(CACHED_BIN) === binarySha : otherRelease) return CACHED_BIN;
    logErr(`cached ${BIN_NAME} cannot be verified against this package; downloading again`);
    rmSync(CACHED_BIN, { force: true });
  }

  const ext = IS_WINDOWS ? "zip" : "tar.gz";
  const assetName = `webclaw-${RELEASE_TAG}-${tgt}.${ext}`;
  const base = `https://github.com/${REPO}/releases/download/${RELEASE_TAG}`;
  const archiveSha = otherRelease
    ? await releaseSha256(base, assetName)
    : pinned?.archives?.[assetName];
  if (!archiveSha || (!otherRelease && !binarySha)) {
    throw new Error(
      `no checksum for ${assetName} in this package; refusing to run an unverified binary ` +
        `(set WEBCLAW_MCP_BIN to a binary you trust)`,
    );
  }

  mkdirSync(CACHE_DIR, { recursive: true });
  const archivePath = join(CACHE_DIR, assetName);
  const tmpPath = `${archivePath}.download`;

  logErr(`fetching ${assetName} (first run for ${RELEASE_TAG}) ...`);
  await getFile(`${base}/${assetName}`, tmpPath);
  verify(tmpPath, archiveSha, assetName);

  renameSync(tmpPath, archivePath);
  extract(archivePath, CACHE_DIR);

  const extractedDir = join(CACHE_DIR, `webclaw-${RELEASE_TAG}-${tgt}`);
  const extractedBin = join(extractedDir, BIN_NAME);
  if (!existsSync(extractedBin)) {
    throw new Error(`binary missing after extract: ${extractedBin}`);
  }
  if (binarySha) verify(extractedBin, binarySha, BIN_NAME);
  copyFileSync(extractedBin, CACHED_BIN);
  if (!IS_WINDOWS) chmodSync(CACHED_BIN, 0o755);

  try {
    rmSync(extractedDir, { recursive: true, force: true });
    rmSync(archivePath, { force: true });
  } catch {
    /* non-fatal */
  }

  logErr(`installed ${BIN_NAME} for ${RELEASE_TAG} → ${CACHED_BIN}`);
  return CACHED_BIN;
}

async function main() {
  let bin;
  try {
    bin = await ensureBinary();
  } catch (e) {
    logErr(`error: ${e.message}`);
    process.exit(1);
  }

  // Hand off to the real server. stdio:inherit wires the MCP JSON-RPC stream
  // straight through; env passes WEBCLAW_API_KEY and friends unchanged.
  const child = spawn(bin, process.argv.slice(2), {
    stdio: "inherit",
    env: process.env,
  });

  child.on("error", (e) => {
    logErr(`failed to start webclaw-mcp: ${e.message}`);
    process.exit(1);
  });
  child.on("exit", (code, signal) => {
    if (signal) {
      // Re-raise the signal so the parent's exit reflects it.
      process.kill(process.pid, signal);
    } else {
      process.exit(code ?? 0);
    }
  });

  // Forward termination signals to the child so clients can stop the server.
  for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(sig, () => {
      if (!child.killed) child.kill(sig);
    });
  }
}

main();
