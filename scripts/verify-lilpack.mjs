import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { createServer } from "node:net";
import { cp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const lilpack = process.argv[2] ?? path.join(root, "target/release/lilpack");
const compiler = process.argv[3] ?? path.join(root, "target/release/lilscript");
const verification = path.join(root, "target/verification/lilpack");
const app = path.join(verification, "app");
const dist = path.join(verification, "dist");

await rm(verification, { recursive: true, force: true });
await mkdir(verification, { recursive: true });
await cp(path.join(root, "tests/bundles/foreign"), app, { recursive: true });

assert.throws(
  () =>
    execFileSync(
      lilpack,
      ["build", path.join(app, "main.lil"), "--root", app, "--out-dir", app],
      {
        cwd: root,
        env: { ...process.env, LILSCRIPT_COMPILER: compiler },
        stdio: "pipe",
      },
    ),
  (error) => /refusing to empty broad output directory/u.test(error.stderr),
);

execFileSync(
  lilpack,
  ["build", path.join(app, "main.lil"), "--root", app, "--out-dir", dist],
  {
    cwd: root,
    env: { ...process.env, LILSCRIPT_COMPILER: compiler },
    stdio: "inherit",
  },
);

const manifest = JSON.parse(
  await readFile(path.join(dist, "lilpack.manifest.json"), "utf8"),
);
assert.equal(manifest["index.html"].isEntry, true);
const bundle = await readFile(
  path.join(dist, manifest["index.html"].file),
  "utf8",
);
assert.match(bundle, /return\s+[A-Za-z_$][\w$]*\+[A-Za-z_$][\w$]*/u);
assert.match(bundle, /22/u);
assert.doesNotMatch(bundle, /:\s*number/u);
assert.doesNotMatch(bundle, /\.ts["']/u);
assert.doesNotMatch(bundle, /modulepreload|MutationObserver/u);

const distMap = path.join(verification, "dist-map");
execFileSync(
  lilpack,
  [
    "build",
    path.join(app, "main.lil"),
    "--root",
    app,
    "--out-dir",
    distMap,
    "--sourcemap",
    "--objective",
    "brotli",
  ],
  {
    cwd: root,
    env: { ...process.env, LILSCRIPT_COMPILER: compiler },
    stdio: "inherit",
  },
);
const mapManifest = JSON.parse(
  await readFile(path.join(distMap, "lilpack.manifest.json"), "utf8"),
);
const sourceMap = JSON.parse(
  await readFile(path.join(distMap, `${mapManifest["index.html"].file}.map`), "utf8"),
);
assert.equal(sourceMap.version, 3);
assert.ok(
  Array.isArray(sourceMap.sources) &&
    sourceMap.sources.some((source) => source.endsWith("main.lil")),
  `expected Lilscript source map to preserve main.lil, got ${JSON.stringify(sourceMap.sources)}`,
);

const previewPort = await freePort();
const preview = spawn(
  lilpack,
  ["preview", "--root", app, "--out-dir", dist, "--port", String(previewPort)],
  {
    cwd: root,
    env: { ...process.env, LILSCRIPT_COMPILER: compiler },
    stdio: ["ignore", "pipe", "pipe"],
  },
);
let previewOutput = "";
preview.stdout.on("data", (chunk) => (previewOutput += chunk));
preview.stderr.on("data", (chunk) => (previewOutput += chunk));
try {
  const previewBase = `http://127.0.0.1:${previewPort}`;
  await waitFor(async () => (await fetch(previewBase)).ok, 15_000);
  const previewHtml = await fetchText(`${previewBase}/`);
  assert.match(previewHtml, /assets\/index-/u);
  const previewJs = await fetchText(`${previewBase}/${manifest["index.html"].file}`);
  assert.equal(previewJs, bundle);
} catch (error) {
  throw new Error(`${error.message}\nLilpack preview output:\n${previewOutput}`, {
    cause: error,
  });
} finally {
  preview.kill("SIGTERM");
  await Promise.race([
    new Promise((resolve) => preview.once("exit", resolve)),
    new Promise((resolve) => setTimeout(resolve, 2_000)),
  ]);
}

const port = await freePort();
const server = spawn(
  lilpack,
  ["dev", path.join(app, "main.lil"), "--root", app, "--port", String(port)],
  {
    cwd: root,
    env: { ...process.env, LILSCRIPT_COMPILER: compiler },
    stdio: ["ignore", "pipe", "pipe"],
  },
);
let output = "";
server.stdout.on("data", (chunk) => (output += chunk));
server.stderr.on("data", (chunk) => (output += chunk));

try {
  const base = `http://127.0.0.1:${port}`;
  await waitFor(async () => (await fetch(base)).ok, 15_000);
  const html = await fetchText(`${base}/`);
  assert.match(html, /\/@vite\/client/u);
  assert.match(html, /main\.lil\?import/u);

  const lilscript = await fetchText(`${base}/main.lil?import`);
  assert.match(lilscript, /from\s*["']\/host\.ts["']/u);
  assert.match(lilscript, /import\.meta\.hot\.accept/u);

  const typescript = await fetchText(`${base}/host.ts`);
  assert.match(typescript, /from\s*["']\/math\.ts["']/u);
  assert.doesNotMatch(typescript, /:\s*number/u);

  await writeFile(
    path.join(app, "value.lil"),
    "export int left() {\n  return 21;\n}\n",
  );
  await waitFor(async () => {
    const code = await fetchText(`${base}/main.lil?import&t=${Date.now()}`);
    return /21/u.test(code);
  }, 15_000);

  await writeFile(
    path.join(app, "math.ts"),
    "export function sum(left: number, right: number): number {\n  return left - right;\n}\n",
  );
  await waitFor(async () => {
    const code = await fetchText(`${base}/math.ts?t=${Date.now()}`);
    return /left\s*-\s*right/u.test(code) && !/:\s*number/u.test(code);
  }, 15_000);
} catch (error) {
  throw new Error(`${error.message}\nLilpack output:\n${output}`, { cause: error });
} finally {
  server.kill("SIGTERM");
  await Promise.race([
    new Promise((resolve) => server.once("exit", resolve)),
    new Promise((resolve) => setTimeout(resolve, 2_000)),
  ]);
}

console.log("Lilpack Vite build, TypeScript delivery, and hot reload passed.");

async function fetchText(url) {
  const response = await fetch(url);
  assert.equal(response.status, 200, `${url} returned ${response.status}`);
  return response.text();
}

async function waitFor(check, timeout) {
  const deadline = Date.now() + timeout;
  let lastError;
  while (Date.now() < deadline) {
    try {
      if (await check()) return;
    } catch (error) {
      lastError = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 75));
  }
  throw lastError ?? new Error(`condition was not met within ${timeout}ms`);
}

async function freePort() {
  const server = createServer();
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  await new Promise((resolve) => server.close(resolve));
  return address.port;
}
