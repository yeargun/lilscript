# Lilpack

Parent: [Delivery](README.md). Bin: `src/bin/lilpack.rs`. Bridge: `tooling/lilpack/vite-runtime.mjs`.

Lilpack is **not** a second optimizer. It launches Vite with a plugin that shells out to `lilscript`:

```
lilscript <file> --target js-module --delegate-bundling [--mode development|production] [--objective raw|gzip|brotli] [--source-maps inline]
```

`--delegate-bundling` forces `bundle.mode = single`. Vite then tree-shakes and chunks the mixed graph (TS, CSS, WASM, workers, assets) using Vite’s semantics. Production hashing and `lilpack.manifest.json` are Lilpack/Vite output, distinct from LilScript’s `<entry>.manifest.json` in `split` mode.

## Dev, build, and preview

| | Dev (`lilpack dev`) | Production (`lilpack build`) | Preview (`lilpack preview`) |
|---|---|---|---|
| Candidate search | off (`--mode development`) | project `lilscript.toml` (or `--objective raw\|gzip\|brotli`) | serves built `--out-dir` |
| Source maps | inline D2 maps forwarded to Vite | optional via `--sourcemap` (chains LilScript D2 maps into `.map`) | served with assets |
| HMR | Vite + LilScript dependency JSON (`--print-dependencies`) | n/a | n/a |
| `hotAccept` / `hotDispose` | optional entry exports; no args, `void` | not a runtime | n/a |

Lilpack resolves a compatible Node runtime (`^20.19 || >=22.12`) from `LILPACK_NODE`, `$PATH`, or `nvm` as a fallback.

Without `hotAccept`, Vite falls back to normal propagation / reload. JS/TS/asset HMR stays Vite’s.

## Why this split

Closed-world proofs need the whole `.lil` graph. Vite already understands npm and assets. Lilpack composes them without making TypeScript the application language. `import extern` is the typed seam.

Do not expect Lilpack to run LilScript’s `split` planner on `.lil` modules. If you need compiler-scored lazy chunks, compile with `lilscript --target js-module` and `bundle.mode = split` on a LilScript-only (or pre-bundled) graph.
