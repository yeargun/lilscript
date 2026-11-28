import { spawn, spawnSync } from "node:child_process";
import path from "node:path";
import readline from "node:readline";
import { pathToFileURL } from "node:url";

const options = parseArguments(process.argv.slice(2));
const vite = await import(pathToFileURL(options.vite).href);

if (options.command === "preview") {
  const server = await vite.preview({
    root: options.root,
    base: options.base,
    configFile: false,
    clearScreen: false,
    build: {
      outDir: options.outDir,
    },
    preview: {
      host: options.host,
      port: options.port,
      strictPort: true,
      open: options.open,
    },
  });
  console.log("\n  Lilpack preview server");
  server.printUrls();
} else if (options.command === "dev") {
  const plugin = lilscriptPlugin(options);
  const server = await vite.createServer({
    root: options.root,
    base: options.base,
    cacheDir: path.join(options.root, ".lilpack/cache"),
    appType: "spa",
    configFile: false,
    clearScreen: false,
    plugins: [plugin],
    server: {
      host: options.host,
      port: options.port,
      strictPort: true,
      open: options.open,
    },
  });
  await server.listen();
  console.log("\n  Lilpack dev server");
  server.printUrls();
} else {
  const plugin = lilscriptPlugin(options);
  await vite.build({
    root: options.root,
    base: options.base,
    cacheDir: path.join(options.root, ".lilpack/cache"),
    appType: "spa",
    configFile: false,
    clearScreen: false,
    plugins: [plugin],
    build: {
      outDir: options.outDir,
      emptyOutDir: true,
      manifest: "lilpack.manifest.json",
      modulePreload: { polyfill: false },
      minify: options.minify ? "oxc" : false,
      sourcemap: options.sourcemap,
      // Lilscript emits modern ESM. `esnext` keeps Vite 8 on its Rolldown/Oxc
      // path instead of pulling the deprecated optional esbuild transpiler in.
      target: "esnext",
      rollupOptions: {
        input: path.join(options.root, "index.html"),
      },
    },
  });
}

function lilscriptPlugin(options) {
  const dependencyOwners = new Map();
  const ownerDependencies = new Map();
  const entryUrl = `/${path.relative(options.root, options.entry).split(path.sep).join("/")}`;
  const entryRequest = options.command === "dev" ? `${entryUrl}?import` : entryUrl;
  const worker = options.command === "dev" ? createCompilerWorker(options) : null;

  return {
    name: "lilpack:lilscript",
    enforce: "pre",

    configureServer(server) {
      if (!worker) return;
      server.httpServer?.once("close", () => worker.close());
    },

    transformIndexHtml: {
      order: "pre",
      handler(html) {
        if (html.includes(entryRequest)) return html;
        if (html.includes(entryUrl)) {
          return options.command === "dev"
            ? html.replaceAll(entryUrl, entryRequest)
            : html;
        }
        return {
          html,
          tags: [
            {
              tag: "script",
              attrs: { type: "module", src: entryRequest },
              injectTo: "body",
            },
          ],
        };
      },
    },

    async transform(_source, id) {
      const file = cleanModuleId(id);
      if (path.extname(file) !== ".lil") return null;

      if (worker) {
        const compiled = await worker.compileDev(file);
        const dependencies = compiled.dependencies.map(normalizeFile);
        trackDependencies(file, dependencies, ownerDependencies, dependencyOwners);
        for (const dependency of dependencies) this.addWatchFile(dependency);
        let { code, map } = extractInlineSourceMap(compiled.code);
        code = addHotBoundary(code);
        return { code, map };
      }

      const dependencies = compilerDependencies(file, options);
      trackDependencies(file, dependencies, ownerDependencies, dependencyOwners);
      for (const dependency of dependencies) this.addWatchFile(dependency);

      let { code, map } = compileLilscript(file, options);
      return { code, map };
    },

    handleHotUpdate(context) {
      const changed = normalizeFile(context.file);
      const owners = dependencyOwners.get(changed);
      if (!owners || owners.size === 0) return;
      if (owners.size === 1 && owners.has(changed)) return;

      const affected = new Set(context.modules);
      for (const owner of owners) {
        const modules = context.server.moduleGraph.getModulesByFile(owner);
        if (!modules) continue;
        for (const module of modules) {
          context.server.moduleGraph.invalidateModule(
            module,
            new Set(),
            context.timestamp,
            true,
          );
          affected.add(module);
        }
      }
      return [...affected];
    },
  };
}

function createCompilerWorker(options) {
  let child = null;
  let rl = null;
  let nextId = 1;
  let closed = false;
  const pending = new Map();

  function rejectAll(error) {
    for (const { reject } of pending.values()) reject(error);
    pending.clear();
  }

  function ensureRunning() {
    if (child && !child.killed) return;
    child = spawn(options.compiler, ["--server"], {
      cwd: options.root,
      stdio: ["pipe", "pipe", "pipe"],
    });
    let stderr = "";
    child.stderr.setEncoding("utf8");
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
    rl.on("line", (line) => {
      if (!line.trim()) return;
      let response;
      try {
        response = JSON.parse(line);
      } catch {
        return;
      }
      const entry = pending.get(response.id);
      if (!entry) return;
      pending.delete(response.id);
      if (response.ok) {
        entry.resolve(response);
      } else {
        entry.reject(new Error((response.error || "Lilscript compilation failed").trim()));
      }
    });
    child.on("error", (error) => {
      child = null;
      rl?.close();
      rl = null;
      rejectAll(new Error(`failed to run Lilscript server: ${error.message}`));
    });
    child.on("exit", (code) => {
      child = null;
      rl?.close();
      rl = null;
      if (!closed && pending.size > 0) {
        rejectAll(
          new Error(
            (stderr || `Lilscript server exited unexpectedly with status ${code}`).trim(),
          ),
        );
      }
    });
  }

  function close() {
    closed = true;
    if (!child) return;
    const proc = child;
    child = null;
    rl?.close();
    rl = null;
    try {
      proc.stdin.end('{"op":"shutdown"}\n');
    } catch {
      // ignore broken pipe on shutdown
    }
    proc.kill("SIGTERM");
  }

  process.once("exit", close);

  return {
    compileDev(file) {
      ensureRunning();
      const id = nextId++;
      const payload = JSON.stringify({
        id,
        op: "compile_dev",
        path: file,
        config: options.config ?? null,
        source_maps: true,
      });
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject });
        child.stdin.write(`${payload}\n`, (error) => {
          if (error) {
            pending.delete(id);
            reject(error);
          }
        });
      });
    },
    close,
  };
}

function compileLilscript(file, options) {
  const wantMap = options.command === "dev" || options.sourcemap;
  const args = [
    "--target",
    "js-module",
    "--mode",
    options.command === "dev" ? "development" : "production",
    "--delegate-bundling",
  ];
  if (options.objective && options.command === "build") {
    args.push("--objective", options.objective);
  }
  if (options.profile && options.command === "build") {
    args.push("--profile", options.profile);
  }
  if (wantMap) {
    args.push("--source-maps", "inline");
  }
  const result = invokeCompiler(file, args, options);
  return wantMap ? extractInlineSourceMap(result.stdout) : { code: result.stdout, map: null };
}

function extractInlineSourceMap(output) {
  const match = output.match(
    /\r?\n\/\/# sourceMappingURL=data:application\/json(?:;charset=utf-8)?;base64,([A-Za-z0-9+/=]+)\s*$/u,
  );
  if (!match || match.index === undefined) return { code: output, map: null };
  const code = output.slice(0, match.index);
  try {
    const map = JSON.parse(Buffer.from(match[1], "base64").toString("utf8"));
    return { code, map };
  } catch {
    return { code: output, map: null };
  }
}

function compilerDependencies(file, options) {
  const result = invokeCompiler(
    file,
    [
      "--target",
      "js-module",
      "--mode",
      "development",
      "--delegate-bundling",
      "--print-dependencies",
    ],
    options,
  );
  try {
    const metadata = JSON.parse(result.stdout);
    if (metadata.version !== 1 || !Array.isArray(metadata.files)) {
      throw new Error("unsupported metadata shape");
    }
    return metadata.files.map(normalizeFile);
  } catch (error) {
    throw new Error(`Lilscript returned invalid dependency metadata: ${error.message}`);
  }
}

function invokeCompiler(file, args, options) {
  const compilerArgs = [file, ...args];
  if (options.config) compilerArgs.push("--config", options.config);
  const result = spawnSync(options.compiler, compilerArgs, {
    cwd: options.root,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
  if (result.error) {
    throw new Error(`failed to run Lilscript compiler: ${result.error.message}`);
  }
  if (result.status !== 0) {
    throw new Error((result.stderr || "Lilscript compilation failed").trim());
  }
  return result;
}

function trackDependencies(owner, dependencies, ownerDependencies, dependencyOwners) {
  const normalizedOwner = normalizeFile(owner);
  for (const dependency of ownerDependencies.get(normalizedOwner) ?? []) {
    const owners = dependencyOwners.get(dependency);
    owners?.delete(normalizedOwner);
    if (owners?.size === 0) dependencyOwners.delete(dependency);
  }
  const normalizedDependencies = new Set(dependencies.map(normalizeFile));
  ownerDependencies.set(normalizedOwner, normalizedDependencies);
  for (const dependency of normalizedDependencies) {
    let owners = dependencyOwners.get(dependency);
    if (!owners) dependencyOwners.set(dependency, (owners = new Set()));
    owners.add(normalizedOwner);
  }
}

function addHotBoundary(code) {
  const hotAccept = exportedLocal(code, "hotAccept");
  if (!hotAccept) return code;
  const hotDispose = exportedLocal(code, "hotDispose");
  const dispose = hotDispose
    ? `import.meta.hot.dispose(()=>${hotDispose}());`
    : "";
  return `${code}\nif(import.meta.hot){${dispose}import.meta.hot.accept(module=>module?.hotAccept?.());}`;
}

function exportedLocal(code, publicName) {
  const exports = [...code.matchAll(/export\{([^}]*)\}/gu)].at(-1)?.[1];
  if (!exports) return null;
  for (const item of exports.split(",")) {
    const match = item.trim().match(/^([A-Za-z_$][\w$]*)(?:\s+as\s+([A-Za-z_$][\w$]*))?$/u);
    if (match && (match[2] ?? match[1]) === publicName) return match[1];
  }
  return null;
}

function cleanModuleId(id) {
  return normalizeFile(id.split("?", 1)[0].replace(/^\0/u, ""));
}

function normalizeFile(file) {
  return path.resolve(file);
}

function parseArguments(argv) {
  const values = new Map();
  const flags = new Set();
  let command;
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    if (argument === "dev" || argument === "build" || argument === "preview") {
      command = argument;
    } else if (["--open", "--sourcemap", "--no-minify"].includes(argument)) {
      flags.add(argument);
    } else if (argument.startsWith("--")) {
      const value = argv[index + 1];
      if (value === undefined) throw new Error(`missing value for ${argument}`);
      values.set(argument, value);
      index += 1;
    } else {
      throw new Error(`unexpected Lilpack engine argument: ${argument}`);
    }
  }
  if (!command) throw new Error("missing Lilpack command");
  const required =
    command === "preview"
      ? ["--root", "--out-dir", "--vite"]
      : ["--entry", "--root", "--compiler", "--vite"];
  for (const key of required) {
    if (!values.has(key)) throw new Error(`missing ${key}`);
  }
  return {
    command,
    entry: values.has("--entry") ? path.resolve(values.get("--entry")) : null,
    root: path.resolve(values.get("--root")),
    compiler: values.has("--compiler") ? path.resolve(values.get("--compiler")) : null,
    vite: path.resolve(values.get("--vite")),
    config: values.get("--config"),
    objective: values.get("--objective") ?? null,
    profile: values.get("--profile") ?? null,
    base: values.get("--base") ?? "/",
    host: values.get("--host") ?? "127.0.0.1",
    port: Number(values.get("--port") ?? (command === "preview" ? "4173" : "5173")),
    outDir: values.get("--out-dir"),
    open: flags.has("--open"),
    sourcemap: flags.has("--sourcemap"),
    minify: !flags.has("--no-minify"),
  };
}
