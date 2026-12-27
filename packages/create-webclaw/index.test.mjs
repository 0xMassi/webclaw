import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import {
  AI_TOOLS,
  addToCodex,
  addToMcpServers,
  readJsonFile,
} from "./index.mjs";

test("aborts on unparseable JSON instead of overwriting existing config", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-webclaw-"));
  try {
    const file = join(dir, "mcp.json");
    const original = '// comment\n{ "mcpServers": {} }\n';
    writeFileSync(file, original);
    assert.throws(() => addToMcpServers(file, "wc_test"), /Refusing to overwrite/);
    assert.equal(readFileSync(file, "utf-8"), original);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("strips UTF-8 BOM, writes atomically with 0600 mode", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-webclaw-"));
  try {
    const file = join(dir, "mcp.json");
    writeFileSync(file, '\uFEFF{"mcpServers":{"other":{"command":"echo"}}}');
    addToMcpServers(file, "wc_secret");
    const parsed = readJsonFile(file);
    assert.equal(parsed.mcpServers.other.command, "echo");
    assert.equal(parsed.mcpServers.webclaw.env.WEBCLAW_API_KEY, "wc_secret");
    assert.equal(statSync(file).mode & 0o777, 0o600);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("codex config update is idempotent and does not corrupt TOML on second run", () => {
  const dir = mkdtempSync(join(tmpdir(), "create-webclaw-"));
  try {
    const file = join(dir, "config.toml");
    writeFileSync(
      file,
      '[model]\nname = "o3"\n\n[mcp_servers.other]\ncommand = "other"\nargs = ["a", "b"]\n',
    );
    addToCodex(file, "wc_first");
    addToCodex(file, "wc_second");
    const content = readFileSync(file, "utf-8");
    assert.equal((content.match(/\[mcp_servers\.webclaw\]/g) || []).length, 1);
    assert.equal((content.match(/args = \["-y", "@webclaw\/mcp"\]/g) || []).length, 1);
    assert.ok(content.includes('WEBCLAW_API_KEY = "wc_second"'));
    assert.ok(!content.includes("wc_first"));
    assert.ok(content.includes("[mcp_servers.other]"));
    assert.equal(statSync(file).mode & 0o777, 0o600);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("cursor and opencode write only to home directory configs", () => {
  for (const id of ["cursor", "opencode"]) {
    const tool = AI_TOOLS.find((t) => t.id === id);
    assert.ok(tool);
    const p = tool.configPath();
    assert.ok(p.startsWith(homedir()), `${id} config path must be under homedir: ${p}`);
  }
});
