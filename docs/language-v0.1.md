# LilScript Language Contract v0.1

Reasoning (types vs glue, closed world, escape, delivery): [knowledge/language](knowledge/language/README.md). This page is the syntax/semantics contract.

This page is what the compiler accepts today. The target contract is
[language.md](language.md) (version 1, rules R1–R18): each of its clauses names
the v0.1 text it replaces and the task that implements it. When that task lands,
the clause here is deleted; when none is left, this page is retired.

## Identity and compilation model

LilScript is an independent statically typed language. LilScript source is never
parsed as JavaScript or TypeScript, and neither language defines LilScript
semantics. JavaScript and native object code are targets of the same checked,
typed whole-program IR.

Every executable program is analyzed as a closed world. An explicit `extern`
declaration is required to cross into a host boundary. An `extern` function is
a typed call contract for JavaScript or C. An `extern class` plus an `extern`
global declares a typed JavaScript host object such as `document` or `window`.
Values that reach either boundary are considered escaping and must use the
boundary ABI representation.

The entry `.lil` file and every transitive static import form one compilation
unit. One module-graph checker resolves every module boundary, and the unit is
compiled as one program; a source module is not a JavaScript wrapper in the
generated bundle.

### Status markers

This page is the language contract. Where the compiler does not yet implement a
clause, the clause says **Until M…**, naming the task in the
[migration plan](migration/index.md) that implements it, and states what the
compiler does meanwhile.

## Lexical grammar

- Source text is UTF-8.
- Identifiers begin with ASCII `_`, `$`, or a letter and continue with those
  characters or digits.
- Keywords remain reserved for bindings. Property-name positions—including
  aggregate fields and methods, enum variants, record keys, and member access—
  accept keyword names so typed JavaScript interfaces can preserve fields such
  as `async`, `generator`, or `catch` without aliases.
- `//` line comments and `/* ... */` block comments are ignored.
- Statements end with `;`, except blocks and declarations ending in `}`.
- Decimal and hexadecimal (`0x1F`) integer literals and IEEE-754 decimal
  float literals are supported. A float literal has a decimal point or an
  exponent and may start with its point: `1.5`, `.5`, `1e3`, `.25e-2`, `15e-5`,
  each read as JavaScript reads it (the nearest double). An integer literal,
  decimal or hexadecimal, must fit the signed 32-bit range.
- Strings use double quotes. Template strings use backticks and `${expr}`.

### Explicit field-initialization contract

`[language] field_initialization = "explicit"` enables the checked R3 contract:
class fields have declared initializers or are assigned on every normal
constructor path before `this` is read or captured. The default `"legacy"` keeps
implicit field defaults during migration. The migration lint and strict mode
share one checker fact, including branches, early returns and `finally`.
Exception and loop proofs are conservative. This setting applies equally to
JavaScript and native and is independent of effort.

## Types

The migration contract `[language] absence = "unified"` selects R2's single
internal absent value. `T | null` and `T | undefined` retain explicit boundary
pins, and `T??` collapses to `T?`. Optional values must be narrowed before
operations that distinguish absent spellings. Defaults apply to either absent
spelling internally; public defaults retain JavaScript's undefined/omission
contract. See [R2](language.md#4-absence-r2) and the
[configuration tradeoffs](configuration.md#absence-during-migration). The
compatibility default remains `legacy` during port migration.

| LilScript type      | Meaning                                                       | JavaScript representation                         | Native representation                       |
| ------------------- | ------------------------------------------------------------- | ------------------------------------------------- | ------------------------------------------- |
| `int`               | signed 32-bit integer with operator-defined overflow behavior | number with i32 normalization                     | `i32`                                       |
| `number` / `float`  | IEEE-754 binary64 web number                                  | number                                            | `f64`                                       |
| `bool`              | `true` or `false`                                             | boolean                                           | C11 `bool`                                  |
| `string`            | immutable sequence of UTF-16 code units                       | string                                            | length plus UTF-16 code units (`ls_string`) |
| `T[]`               | mutable homogeneous array                                     | optimized array representation                    | runtime array handle                        |
| `Record<T>`         | mutable open string-keyed homogeneous record                  | null-prototype object                             | tagged-value string map handle              |
| `Map<K, V>`         | mutable insertion-ordered key/value collection                | native `Map`                                      | tagged-value map handle                     |
| `Set<T>`            | mutable insertion-ordered unique-value collection             | native `Set`                                      | tagged-value set handle                     |
| `ArrayBuffer`       | fixed-length byte storage                                     | native `ArrayBuffer`                              | owned byte-buffer handle                    |
| `SharedArrayBuffer` | fixed-length storage shared by views                          | native `SharedArrayBuffer`                        | shared-designated byte-buffer handle        |
| `Int8Array`         | signed 8-bit view                                             | native `Int8Array`                                | typed-array view handle                     |
| `Uint8Array`        | unsigned byte view                                            | native `Uint8Array`                               | typed-array view handle                     |
| `Uint8ClampedArray` | clamped unsigned byte view                                    | native `Uint8ClampedArray`                        | typed-array view handle                     |
| `Int16Array`        | signed 16-bit view                                            | native `Int16Array`                               | typed-array view handle                     |
| `Uint16Array`       | unsigned 16-bit view                                          | native `Uint16Array`                              | typed-array view handle                     |
| `Int32Array`        | signed 32-bit view                                            | native `Int32Array`                               | typed-array view handle                     |
| `Uint32Array`       | unsigned 32-bit view (`int` bit pattern)                      | native `Uint32Array`                              | typed-array view handle                     |
| `Float32Array`      | IEEE-754 single-precision view                                | native `Float32Array`                             | typed-array view handle                     |
| `Float64Array`      | IEEE-754 double-precision view                                | native `Float64Array`                             | typed-array view handle                     |
| `Symbol`            | unique opaque identity value                                  | native `Symbol`                                   | unique symbol handle                        |
| `Regex`             | exact ECMAScript regular expression                           | native `RegExp`                                   | unsupported                                 |
| `Task<T>`           | typed asynchronous result                                     | native `Promise`                                  | owned task and FIFO microtask queue          |
| `Generator<T>`      | typed synchronous iterable yielding `T`                       | native generator object                           | owned typed region frame                    |
| `JsValue`           | raw dynamically typed JavaScript boundary value               | unchanged host value                              | unsupported                                 |
| `T?`                | either a `T` value or `null`                                  | `T` or raw `null`                                 | tagged `LilScriptOptional`                  |
| `A \| B`            | value belonging to either member type                         | raw member value                                  | tagged `LilScriptValue` at union boundaries |
| `enum E`            | one value from a closed named variant set                     | zero-based integer discriminant                   | `int32_t` discriminant                      |
| `struct S`          | positional value aggregate                                    | scalars, tuple, or boundary object                | positional C value record                   |
| `class C`           | nominal reference value with methods                          | dissolved record or class at an escaping boundary | pointer to a C record                       |
| `extern class C`    | typed JavaScript host object interface                        | existing host object with exact member names      | unsupported without an explicit user ABI    |
| `func(T...)->R`     | callable value                                                | function/closure                                  | function plus environment                   |
| `C<T...>`           | applied generic class                                         | same nominal class layout                         | pointer with boxed polymorphic fields       |
| `void`              | no value                                                      | no value                                          | no value                                    |

`auto` is a declaration inference marker, not a runtime type. It is legal only
for a local or top-level variable with an initializer.

An `int` widens implicitly to `number`/`float`. Use `number` for ordinary web
numeric values that do not require i32 wrapping. It is the preferred spelling
of the existing `float` representation: arithmetic stays as JavaScript number
operations without `|0` boundaries and native lowering uses binary64. Integer
literals assigned or passed to `number` are promoted before subsequent
arithmetic. Bitwise and shift operators remain `int`-only because JavaScript
itself applies i32 coercion to those operations. Other conversions require an
explicit standard conversion function. Arrays and nominal types do not
implicitly coerce.

Plain closed enums use declaration-order discriminants and do not emit a
JavaScript metadata object:

```lilscript
enum Status { Draft, Active, Sold }

string label(Status status) {
  return match(status) {
    Status.Draft => "draft",
    Status.Active => "active",
    Status.Sold => "sold"
  };
}
```

Every non-wildcard pattern must name a variant of the scrutinee's exact enum.
Duplicate variants, unknown variants, and arms after `_` are rejected. Without
`_`, all declared variants must be covered; `_` may occur only once and last.
The scrutinee is evaluated exactly once and only the selected arm is evaluated.
All arms must have a common assignable result type. Enum values are nominal:
they do not implicitly convert to `int` or to another enum. Declare an external
ABI with `enum Kind: string { Text = "text" }` or `enum Code: int { A = 65 }`.
ABI values are unique; integer values fit int32 and omitted values increment the
previous value. Every string variant declares a string literal. `Kind.from(s)`
returns the matching `Kind?`, `kind.abi` its ABI value, and `kind.ordinal` its
zero-based declaration index. Fields, collections and both targets retain the
ABI value as canonical storage.

`flags enum Access: int { Read = 1, Write = 4 }` declares independent bits.
`|`, `&` and `^` combine the same flag type; `value.has(bits)` tests containment.
Zero is valid, `.from` rejects undeclared bits, and a flag match needs a final
`_` to cover combinations. Implicit bits use declaration order; explicit bits
must remain distinct. There is no flag ordinal. Development crossings check
enum/flag domains without invoking host coercion hooks.

The migration setting `[language] enum_abi = "explicit"` refuses observation of
a plain enum through host, printing, JSON or conversion operations; use a
declared ABI or `.ordinal`. The default `legacy` preserves the old ordinal
observations until qualified port migration. The setting is independent of
target, effort and optimization permissions.

`match` also accepts `int`, `string`, and `bool` literal patterns. Integer and
string matches require a final `_` arm; booleans are exhaustive when both
`true` and `false` are present. Duplicate or mixed-type patterns are rejected.
Negative integer patterns are written directly (`-1 => value`). Scrutinee and
arm evaluation retain the same exact-once and lazy semantics as enum matches.

Payload patterns name a member of a closed nominal union and bind that value:
`match(value) { Text(item) => item.text.length, Count(item) => item.count }`.
Each arm has its own binding, including when a returned closure captures it.
Class identities must be disjoint; tagged shapes must use distinct values of
the same tag field. Cover every member or use a final `_` arm. Generic runtime
distinctions and direct `await` inside payload arms currently receive source
diagnostics; an arm may return an async function's task.

`Record<T>` is an open structural record whose values all have the same static
type. A record literal uses `record { key: value, "quoted-key": value }` and
lowers directly to a null-prototype JavaScript object; it is distinct from a nominal,
fixed-layout `struct`. Duplicate literal keys and mixed value types are
rejected. An empty literal needs an expected `Record<T>` type.

`object { key: value }` is the explicit ordinary-object counterpart. Its static
type is `JsValue`; it has `%Object.prototype%`, preserves own `__proto__` as a
data key, and subsequent reads/writes retain normal getter/setter/proxy
observability. It is JavaScript-only. The optimizer may forward a statically
own data-key read only while the compiler-owned allocation never escapes and is
not written; missing/dynamic keys and escaped objects remain observable. Object
spread is not yet supported.

Member and string-index reads return `T?` because an open key may be absent.
Direct member and index writes require `T`. Compound assignment and update on a
record entry are rejected until presence has been represented by an explicit
place operation; this prevents a missing property from accidentally becoming a
JavaScript `NaN` or concatenated string. Record property names are observable
data and are never mangled. Enumeration follows JavaScript own-property order:
canonical array-index strings first in ascending numeric order, followed by
other strings in insertion order. The null prototype makes inherited names
absent and turns `__proto__` into an ordinary data key on dynamically written
records rather than a prototype mutation.

The portable static record operations are:

- `Object.keys(record)` returns `string[]`;
- `Object.values(record)` returns `T[]` in the same key order;
- `Object.hasOwn(record, key)` returns `bool`;
- `Object.assign(target, source)` mutates and returns `target`; both records
  must have the exact same invariant `Record<T>` type.

`JSON.stringify(value)` returns `string` for `int`, `float`, enum, `string`, `bool`,
`null`, nullable forms of those scalars, and homogeneous arrays or records of
those scalars. Native uses ECMAScript shortest binary64 decimal spelling;
nonfinite numbers stringify as `null`, and negative zero as `0`.
`JSON.parse(string)` returns `JsValue` on either target. Native stores parsed
arrays, ordered records and scalars in its owned tagged representation and
throws a catchable syntax error for invalid JSON. Nested parsing uses an
explicit heap stack. Escapes preserve UTF-16 units, duplicate object keys
replace the prior value, and decimal rounding does not depend on locale.
`JS.assume` can expose a known typed representation with its existing source
precondition; it does not validate an arbitrary schema. This portable transport
does not implement the JavaScript host's object/prototype APIs.

`Regex` uses ECMAScript regular-expression semantics:

```lilscript
Regex sale = new Regex("sale", "gi");
bool first = sale.test("SALE sale");
bool second = sale.test("SALE sale");
string source = sale.source;
string flags = sale.flags;
```

Construction accepts a pattern plus an optional flags string. `test(string)`
preserves JavaScript's stateful `global` and `sticky` behavior. The typed
metadata surface is `source`, `flags`, `global`, `ignoreCase`, `multiline`,
`dotAll`, `sticky`, and `unicode`. Construction and testing remain effectful in
the optimizer because invalid patterns can throw and stateful tests update the
regular expression. Native uses pinned QuickJS libregexp and Unicode 17 for
these typed operations, string search/replacement and mutable `lastIndex`.
Native case conversion uses the same Unicode version. Older JavaScript runtimes
may have older Unicode data. Regex `exec` results and JS callback replacements
remain JavaScript host facilities. Native stack/work resource limits are documented
under `target.native`; exhaustion throws rather than reporting no match.

With the `regex-literals` compression decision enabled **and**
`javascript.assume_pristine_builtins = true`, the JavaScript emitter may
replace a constructor with a literal only for a deliberately narrow,
statically valid pattern and valid-flags subset, and only when the literal is
shorter. The explicit runtime assumption is required because a literal bypasses
the ambient `RegExp` constructor binding; open-world library builds keep the
constructor form. Unsupported escapes or grammar, slashes, line terminators,
duplicate or unknown flags, and incompatible `u`/`v` flags retain
`new RegExp(...)`, preserving runtime error timing. Constants eliminated by
this substitution must have no other uses, so the transformation cannot leave
dead bindings or alter shared-value emission. The release benchmark records raw,
gzip, and Brotli measurements plus runtime, memory, and stateful behavior. Both
variants are Brotli-target builds, so only Brotli is gated; raw and gzip are
diagnostics and may regress.

## Async tasks and exceptions

Functions and methods may be declared `async`; their body
retains the declared inner return type while calls have type `Task<T>`:

```lilscript
async int loadCount() {
  try {
    return await Task.resolve(4);
  } catch (auto error) {
    print(error.message ?? "rejected");
    return 0;
  } finally {
    print("settled");
  }
}
```

`await` is legal only inside an async body and accepts only `Task<T>`.
`Task.resolve(value)` returns `Task<T>`, `Task.reject(reason)` obtains `T` from
its expected task context, and `Task.all(Task<T>[])` returns `Task<T[]>`.
Tasks expose typed `then`, `catch`, and `finally` chains. JavaScript uses native
promises; native C uses owned region frames and a FIFO microtask queue. The async
body runs immediately until its first await. Every await continuation is queued,
even for an already fulfilled task. Native applications drain the queue after
module initialization and before releasing globals. Unhandled rejections fail
that checkpoint and give the application a nonzero exit status. General rejection
reasons are `JsValue`, not assumed error records; their `message` and
`specifier` reads are nullable and use null-safe JavaScript access.

Task resolution adopts another task. `Task.resolve(task)` preserves its identity;
`Task<Task<T>>` denotes the same settled task type as `Task<T>`, including after
generic substitution. Adoption also applies to task-valued union/optional members.
An async declaration still checks body returns against its declared inner type;
its callable result reflects the settled type. A `Task<void>.then` continuation
has no parameter. Finally waits for its callback's returned task, then preserves
the original completion unless the callback throws or rejects.

`throw` accepts any non-`void` value. A try statement requires `catch`,
`finally`, or both. Catch may use `catch (auto error)`,
`catch (JsValue error)`, or omit the binding as `catch { ... }`. Each clause is
lexically scoped. JavaScript's native completion rules are preserved: finally
runs on normal completion, throw, return, break, and continue, and a completion
from finally overrides the earlier one.

Exception regions are emitted as structured JavaScript `try` statements. Locals
assigned inside them stay mutable bindings, so a catch observes every
assignment completed before the exact operation that threw. A catch binding
with no use is omitted (`catch{…}`) when the syntax floor is ES2019 or later.
Native preserves these completions using owned status propagation and lexical
cleanup. Catch values carry portable tagged payloads; JavaScript host operations
on them still require JavaScript. C providers use the documented
[pending/take/raise protocol](native-support.md).

Async and tasks are rejected by the native target rather than
approximated (**until M11.6**).

## Generators

A generator declares its yielded element type after the `generator` modifier.
Calling it returns `Generator<T>`; its body may `yield` one `T`, delegate with
`yield*` to `T[]`, a compatible typed array, or another `Generator<T>`, and may
return only without a value:

```lilscript
generator int range(int stop) {
  for (int value = 0; value < stop; value++) {
    yield value;
  }
}

generator int values() {
  yield* [7, 8];
  yield* range(3);
}

for (int value of values()) {
  print(value);
}
```

Generator methods use the same modifier. Defaults run when the generator is
called, after supplied arguments, even if the iterator is never advanced. A
throwing default throws from that call. The body starts at the first iteration.
JavaScript uses `function*`, `yield`, `yield*`, and `for...of`. A generator with
defaults has an eager call frame around its suspended iterator body; captured
parameters, `this`, `arguments` and reflected arity retain their call semantics.
There is no iterator helper or state-machine runtime. Native compilation uses owned typed region frames. A
regular or arrow-function boundary blocks `yield`, so a nested callback cannot
accidentally suspend its containing generator. Async generators are not yet in
the portable core.

The `compact-generator-star` compression decision compares the equivalent
spellings `function*name` and `function* name`. Lilpack retains both candidates
and accepts the compact form only when the selected whole-artifact codec wins.

## Collection literals, destructuring, and iteration

Array and record literals support left-to-right shallow spread:

```lilscript
int[] copy = [0, ...values, 3];
Record<int> merged = record{...base, count: 2};
```

An array spread operand must be `T[]`; typed arrays are deliberately rejected
until their unboxed native representation can be copied without a hidden boxed
conversion. A record spread operand must have the exact invariant
`Record<T>` value type. Both forms allocate a new collection, preserve source
order, evaluate each operand once, and do not retain the source collection as
an alias.

Destructuring declarations use `auto` because their binding types are inferred:

```lilscript
auto [first, , third, ...tail] = values;
auto {name, "unit-price": price, ...remaining} = listing;
```

An ordinary array or record binding has type `T?`: arrays may be shorter than
their patterns and open records may omit a key. Missing values are normalized
to `null` in JavaScript and use the native optional representation. Array rest
has type `T[]`; record rest has type `Record<T>`. Rest is always last, produces
a shallow copy, and never aliases later source insertion or replacement.
Record rest excludes the named source keys, retains JavaScript own-key order,
and preserves the null-prototype record contract. The right-hand expression is
evaluated exactly once. Duplicate record keys and duplicate binding names are
rejected.

`for (T value of collection)` accepts `T[]` and typed arrays. It uses live
array length, matching JavaScript array-iterator behavior when the loop appends
elements. Lowering uses a direct indexed loop in both JavaScript and native
output; it does not allocate an iterator or callback. Strings are not accepted
because JavaScript string iteration uses Unicode code points while the native
string indexing contract is UTF-16-oriented, and silently combining those
semantics would be target-dependent.

`inline for (T value of [/* const list */])` asks for the loop to be unrolled
at compile time. The iterable must be an array literal of `int`, `float`,
`string`, `bool`, or `null` values. A `break` or `continue` targeting this loop
is rejected; nested ordinary loops retain their own control flow. Shared source
conversion expands the list in order for both targets, with fresh mutable cells
for the element and body declarations in each iteration. Closures retain that
iteration's cells; `return`, exceptions and outer captures keep their meaning.
`policy.tactics.loop-unrolling = "auto"` (the default) and `"on"` honor this pin
at every effort level. `"off"` diagnoses a conflicting pin. Ordinary loops are
unchanged and function inlining is independent. Expansion consumes work and
memory proportional to the expanded body and can increase raw or compressed
size. The old `optimization.for_of_specialize_family` key is refused unless
it is `0`.

`Map<K, V>` and `Set<T>` are mutable and invariant. `Map.get(key)` returns
`V?`; missing keys and stored `null` values therefore have the same result, as
they do after JavaScript lowering with `?? null`. Collection keys use
SameValueZero for floats and identity for reference types. Struct keys and set
elements are rejected because structs have value semantics and no portable
identity contract yet. Native collection storage currently uses deterministic
linear lookup; this is a correctness baseline that a later representation pass
may specialize without changing source semantics.

`ArrayBuffer` and `SharedArrayBuffer` accept one `int` byte length.
The nine core typed-array views (`Int8Array`, `Uint8Array`,
`Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`,
`Float32Array`, `Float64Array`) accept an element length or either buffer type,
support indexed reads and writes, and expose `length`, `byteLength`,
`byteOffset`, and `buffer`. `slice(start, end)` copies; `subarray(start, end)`
creates a zero-copy view. The `end` argument defaults to the view or buffer end.
Integer views wrap on store; `Uint8ClampedArray` clamps into `0..255`.
`Uint32Array` elements are still typed as `int` and use ToInt32 bit-pattern
semantics on read and write. Float views convert through IEEE-754 binary32 or
binary64. Assignment and prefix-update expressions still evaluate to the
numeric value before storage coercion, matching JavaScript typed-array behavior.
This increment deliberately does not expose resizable/growable options,
`DataView`, `BigInt64Array`/`BigUint64Array` (no `BigInt` yet), or `Atomics`.
JavaScript `SharedArrayBuffer` availability remains a host concern; the
ECMAScript host may omit its global constructor, and sharing it across web
agents requires the browser's isolation policy. Native lowering preserves
shared view identity in one process but does not yet claim concurrent or atomic
memory semantics.

`float[]|Float32Array` values support shared indexed reads, writes, and
`length`, allowing configurable numeric kernels to keep one source path while
native code dispatches between boxed arrays and binary32 views.

`Symbol` is constructed with `new Symbol()` or `new Symbol(description)`. Each
value has unique identity; `==` compares references, not descriptions. `Symbol`
and `string` keys may coexist in the same `Map` or `Set`.

Browser object interfaces are declared rather than built into the parser:

```lilscript
extern class Document {
  Element createElement(string tag);
  Element? querySelector(string selector);
}
extern Document document;
```

External globals are read-only bindings, external classes cannot be constructed,
and declared member accesses emit direct JavaScript property operations. Their
global and member names are exact; no configuration renames them (the old
`mangle.extern_fields` switch is retired). Host property reads and methods are
effectful unless a method has a trusted `pure` contract. The C and native targets
reject host-object access because the Web platform has no portable C ABI. See
[web-platform.md](web-platform.md) for the complete implemented boundary and
current Web IDL limitations.

`JsValue` is the narrow escape hatch for JavaScript APIs whose public input
domain is genuinely dynamic. It may cross an `extern` or exported boundary and
accepts any non-`void` LilScript value, but it does not enable arbitrary member
dispatch. Its implemented operations are deliberately explicit:

- `value.truthy()` applies JavaScript truthiness;
- `value.isArray()` applies `Array.isArray(value)` without claiming an element type;
- `value.isObject()` applies `typeof value == "object"` (and therefore includes `null`);
- `value.length` returns the raw JavaScript numeric length as `float`;
- `value[index]`, for a numeric or string index, remains `JsValue`;
- `for (string key in value)` emits direct JavaScript `for-in`, including inherited enumerable string keys and without allocating `Object.keys(...)`;
- `value is string`, `value is float`, and `value is bool` are sound narrowing guards. JavaScript numbers must use `float`; array and function signatures cannot be proven by `typeof` and are rejected as narrowing targets.
- `JS.construct(ctor, ...args)` evaluates `new ctor(...args)`. The callee is required; up to six further `JsValue` arguments are constructor arguments. C/native targets reject it.

Thirteen typed JavaScript adapter primitives create ordinary host-callable
functions without weakening the callback's static signature:

- `JS.methodN(func(JsValue, ...N JsValue parameters) -> JsValue)`, for each
  integer `N` from `0` through `10`, passes the wrapper's `this` followed by
  its first `N` call arguments;
- `JS.methodRest(func(JsValue, JsValue) -> JsValue)` passes `this` and the
  wrapper's real JavaScript `arguments` object;
- `JS.staticRest(func(JsValue) -> JsValue)` passes only that `arguments`
  object.

Each evaluation returns a fresh constructible ordinary function. Each
`methodN` wrapper has JavaScript `length == N`; both rest wrappers have
`length == 0`. The checker resolves these operations by builtin identity and
checks the exact callback arity and types; an unrelated extern with the same
spelling has no special behavior. C/native targets reject all thirteen
adapters.

A callback private to its adapter (a lambda whose one use is the adapter's
argument, or a lambda or function in a cell whose one read is, in the same
region) is the wrapper itself: one ordinary function per callback, never a
body shared by several (plan M8.2 A1, law P1). Its receiver parameter reads
`this`, or an alias of it where a nested function with its own `this` reads
it or the program assigns it; a rest list read only as `list[k]` for constant
`k` is named parameters whose declared `length` stays 0 (`p=void 0`), and any
other rest list reads `arguments`. It is anonymous where the contract observes
names (`keep_function_names`, or a published value under
`keep_published_function_names`); otherwise its name, like any internal
function's, is unobservable and may be the one JavaScript infers from its
binding or key (language R6). A callback that reads the enclosing `this` or
`arguments`, suspends, or is not private keeps a compiler-private shared
factory, until R7's receivers retire the adapters (plan M10.4).

String concatenation may consume a guarded `JsValue` and uses JavaScript's
ordinary coercion. An unguarded Symbol therefore throws exactly as it would in
JavaScript. A declared `extern JsValue arguments;` refers to the current
function's JavaScript `arguments` object; the compiler spells that function
as an ordinary function, never an arrow. Every `JsValue` operation is rejected
by the C/native target rather than receiving a different approximation.

Equality with a `JsValue` operand is JavaScript's dynamic equality: `a == b`
and `a != b` are JavaScript's `==` and `!=`, with their coercions, and an
operand that is not `null` and not a proved primitive makes the comparison an
observable evaluation point (below). `JS.strictEqual(a, b)` and
`JS.strictNotEqual(a, b)` are the strict forms, `===` and `!==`. Plan task M10.9
may change the default by owner ruling (strict against primitive literals, an
explicit loose form otherwise).

`JsValue` does not carry a blanket purity assumption. An operation that can run
user-controlled JavaScript coercion (`Symbol.toPrimitive`, `valueOf`, or
`toString`), trigger a proxy trap or revoked-proxy check, or throw during a
dynamic conversion is an observable evaluation point. This includes applicable
dynamic arithmetic/equality/string conversion, dynamic indexing and property
inspection, and `isArray()` on an unknown host value. Such an evaluation is not
deleted merely because its result is unused, is not merged with an equal-looking
evaluation, stays in source order, and makes a declared `pure` function invalid
(checked since M6.3; see Purity below).
Non-coercive operations such as truthiness, `typeof`-based narrowing, and nullish
tests remain pure when their operands need no observable access.

Postfix `?` makes a value type nullable. `null` is assignable only to a nullable
type, and `auto value = null;` is rejected because it has no concrete value type
to infer. Nullable values may be compared with `null`, their underlying value,
or another compatible nullable. JavaScript keeps raw `null`; native code uses a
tagged payload so nullable primitives and aggregates have the same semantics.
Direct `value != null` guards narrow `value` inside the true branch, while
`value == null` narrows it inside the false branch. Assignment invalidates the
narrowing. This permits guarded member, method, and index access without a
runtime wrapper in JavaScript; native code emits a typed tagged-payload unwrap.
When one branch of a direct null or member guard guarantees return, the other
branch's narrowing continues after the `if`; assigning the binding invalidates
that narrowing. Compound-condition narrowing is not part of this increment.

Infix `|` forms a first-class union type. Parentheses control postfix binding,
so `(string | int)[]` is an array whose elements may be strings or integers,
while `string | int[]` is either one string or one integer array. Assignments,
returns, generic inference, callbacks, fields, and arrays accept any declared
member. JavaScript erases the union after static checking. Native code keeps
concrete values unboxed and uses `LilScriptValue` only when a value crosses a
union boundary; equality and string conversion dispatch on that tag. A
default-constructed union field uses the first member's default value.

`value is Type` tests one concrete union member and narrows an identifier in
both branches. `!` swaps the branch narrowings. Guards are deliberately limited
to runtime categories that have identical JavaScript and native semantics:
`int`/`float` numbers, `string`, `bool`, arrays, and functions. A guard is
rejected when another member has the same runtime category, so `int | float`
cannot be distinguished with `is`; no target-dependent reflection is exposed.
JavaScript lowers guards to `typeof` or `Array.isArray`, while native code tests
the union tag and unboxes the narrowed member.
For `(A | B)?`, a preceding `value != null` guard first narrows to `A | B`;
member guards then narrow that union normally and native lowering composes the
optional-payload and union-tag unwraps.

Generic functions declare type parameters after the function name. Calls infer
their type arguments from ordinary values and callback parameter/return types:

```lilscript
T apply<T>(T value, func(T)->T transform) {
  return transform(value);
}

int answer = apply(20, (int value) => value + 22);
```

Generic classes declare parameters after the class name. Applied types use
angle brackets; constructor calls may state arguments explicitly or infer them
from constructor values and the expected binding type:

```lilscript
class Cell<T> {
  T value;
  func(T)->T transform;

  init(T value, func(T)->T transform) {
    this.value = value;
    this.transform = transform;
  }
}

Cell<int> cell = new Cell(2, (int value) => value * 3);
```

JavaScript erases generic types after checking. Native C stores abstract type
parameters in `LilScriptValue` and boxes or unboxes at direct-call and field
boundaries. Native closures use one universal calling convention, so a concrete
callback remains callable through `func(T...)->R`. Polymorphic functions are
not inlined until the optimizer can substitute their call-site types.

Integer addition, subtraction, negation, `&`, `|`, and `^` wrap to signed
32-bit two's-complement values. `<<` shifts the bit pattern left, `>>` sign
extends, and `>>>` shifts the unsigned bit pattern before reinterpreting the
result as a signed `int`; every shift count is masked with `31`. Ordinary integer multiplication evaluates the operands
as IEEE-754 binary64 numbers and then applies signed-i32 normalization, matching
JavaScript's `(left * right) | 0` even when the rounded product exceeds the
exact-integer range. `Math.imul(left, right)` is a typed, pure intrinsic that
instead returns the exact low 32 bits of the product. The compiler never
rewrites ordinary multiplication into `Math.imul`, and it never rewrites an
explicit `Math.imul` into ordinary multiplication. The two operations agree
when the binary64 product is exact but can differ for large operands.

Integer division truncates toward zero; division or remainder by zero produces
`0` on every target. These are language guarantees shared by JavaScript and
native output. A source-written live `value | 0` is an explicit JavaScript
lowering obligation and remains `|0` under every objective; dead enclosing code
may still disappear. JavaScript may drop compiler-generated, proven-redundant
signed-i32 normalization; no configuration changes that (the old priorities and
`javascript.integer_coercions` are retired). Overflow-capable operations still wrap. Float arithmetic follows IEEE-754 binary64 behavior.

## Declarations

```lilscript
int count = 5;
float ratio = 3.14;
string name = "LilScript";
bool enabled = true;
string? subtitle = null;
auto inferred = count * 2;
int[] values = [1, 2, 3];
func(int)->int twice = (int value) => value * 2;
```

Bindings are block scoped. Reading before declaration is invalid. A binding may
shadow one from an outer scope but cannot be declared twice in one scope.
Every runtime variable declaration requires an initializer; fields are the only
declarations initialized by their aggregate or class representation.

## Modules

LilScript modules use named, relative imports. The `.lil` extension may be
omitted. A side-effect-only import is also supported.

```lilscript
import { square, Point as Coordinate } from "./math";
import "./startup.lil";

export pure int area(int width, int height) {
  return width * height;
}

export { Coordinate };
export { internalHelper as publicHelper };

// `export class Coordinate` remains type-only. Publish a runtime constructor
// explicitly when JavaScript consumers must call `new` or observe `.name`.
export constructor Coordinate;
export constructor InternalWidget as Widget;
```

Only explicitly exported top-level functions, variables, structs, classes, and
externs can be imported. Imported names may be aliased with `as`, types
included (`import { Node as TreeNode } from "./tree";`). Every top-level name
belongs to its module's scope: module-private functions, variables, structs,
classes, extern classes and enums with equal names in different files do not
collide, and each is its own declaration. A type is in scope only where its
module declares or imports it; a value of another module's class may still
flow in through a function's type, and its members are that class's. One scope
still refuses two declarations of one name ("duplicate type declaration").
Two declarations of one spelling are different types: a value of one is not a
value of the other, and the diagnostic names both declarations.

An `extern` function or global is one host binding, whichever modules declare
it, so its declarations must state one contract. A contract that mentions an
extern class names one declaration of it: import the class rather than
redeclaring it in a second module.

`export constructor Name [as PublicName];` is the runtime constructor-value
form. It publishes a named ES class: the constructor's name (the class's own,
not the alias), arity (parameters before the first default) and
constructibility, the prototype methods and their arity, and the public export
alias. It requires a non-`object`, non-extern class in the module's scope. A
zero-arity constructor is synthesized when a published class omits `init`;
a published class that inherits must state `init` with `super(...)`. One
external name may export both a class's type and its constructor
(`export class Box …` with `export constructor Box;`). Ordinary `export class`
continues to export only the instance type and may dissolve completely.
Importing that dual name binds both the nominal type and the canonical
constructor, including under an alias. A barrel forwards the type with
`export {Box};` and the value with `export constructor Box;`; a type-only
import does not authorize a constructor re-export. Dynamic namespaces expose
the runtime constructor under its exported name.

Declared shapes are plain reference objects with checked fields:

```lil
shape Token {
    tag string kind = "text";
    data int start;
    data int? end;
    accessor int width;
}
Token token = Token{start: 2, width: 5};
Token copy = Token{...token, end: 8};
```

`data` fields promise own data properties at a host crossing. `accessor` reads
and writes may call host getters and setters, including when a read's result is
unused. A shape has no constructor value, prototype methods or `new` operation.
Assignment aliases its reference. Private shapes use the ordinary property
mangling permission; reflected shapes preserve their declared keys.

A keyed literal must supply every non-optional field without an initializer.
Spread evaluates its operand once and reads only the fields of its declared
shape, in declaration order. Extra host keys are ignored. The result owns data
properties, including `__proto__`; inherited setters do not receive them.
An absent optional spread field leaves an earlier entry intact, or selects the
destination's initializer if no earlier entry supplied that field. Explicit
absence overrides the initializer. Initializers run only where needed.
Optional keys are omitted on construction, deleted on an absent write and
created as own data properties on a present data-field write.

`A & B` joins declared shape views. Shared keys must agree in type and
`data`/`accessor` kind, including forward declarations. Use a contextual joined
type for bare spread literals: `A & B joined = {...a, ...b};`. Generic named
literals receive their arguments from the contextual type, as in
`Box<int> box = Box{value: 1};`. An erased public field of type `T` needs
concrete type arguments: `T = int?` omits absent keys, whereas `T = JsValue`
keeps a present `null`. The checker refuses that unresolved storage contract;
S4's generic transport work owns its completion.

A shape may declare one immutable `tag` with a string, int or bool literal.
Construction supplies it automatically; an explicit override must be the same
literal, and spread must preserve it. `value is Token` and `value as? Token`
check this declared tag. Tests do not invent constructor identity or inspect
other fields. A dynamic tag getter is evaluated once per test; development
checks validate the resulting shape when a checked cast admits it.

Public shape/class fields containing concrete value structs use named public
objects. Reads decode value snapshots, and writes encode them without changing
reference identity or value-copy behavior. Nested updates read the current
root after their RHS, so callback changes to sibling fields survive.
`checks = "development"` validates shape data descriptors and nested shape or
struct data at crossings, handles recursive shape graphs, and checks accessor
results where they are read. Production trusts these contracts. Native shape
storage is currently refused at checking; N2 owns its implementation.

A published class's identity is observed, so it stays a JavaScript class, and
so does every class sharing its internal inheritance chain: its bases, which
stay named classes linked by `extends`/`super`, and every class that extends
it. A hosted class (language R6: its instances cross to JavaScript through
`as JsValue`, an implicit erasure to a `JsValue` slot, an extern parameter, an
export's result, a throw or a callback result) is kept the same way, with its
whole chain, when JavaScript can name one of its methods. Where a typed
boundary (an export, an extern) hands JavaScript the class, every method is a
prototype method. Where the program erases the class to `JsValue`, the
prototype has the methods whose names the program reads or calls on a
`JsValue` (`v.k`, `v?.k`, `v["k"]`), so the program's own dynamic calls, and the
host's calls by those names, reach them. A value arriving from JavaScript
(`JS.assume`, an `is` test, an extern result, a callback parameter) hosts
nothing: an instance it names left through an outbound crossing. A method
whose signature has a value struct or a non-value parameter stays off such a
prototype, because only a published class declares that ABI adaptation.
JavaScript may reshape an instance it holds, so a LilScript call of such a
class's method stays bound to the method body and is never a member call
through the prototype. Shapes stay object literals. Each such construction
is `new`, and each instance is a real instance, so `instanceof` holds for
instances LilScript creates as well. A JavaScript caller
reaches the prototype methods of a published class and of the classes it
extends; they call the same statically dispatched bodies LilScript code calls,
and apply the source's parameter defaults to omitted arguments. A prototype
method is its body, with its receiver as `this`, also when LilScript code
calls it: such a call is then a member call on its receiver (`v.dot(w)`), with
no forwarding method and no second copy of the body. A body that a descendant
overrides stays shared behind a forwarding method, so a static call keeps
reaching it. A body that `super.f(...)` calls reach is in its class too when
each of its static calls is such a call from a prototype method of a published
class below it: that call is then JavaScript's own `super.f(...)`. Otherwise
(a `super.f(...)` call in `init`, or another static call of an overridden body)
it stays shared behind a forwarding method. Whether a LilScript call of a published class's method sees
a JavaScript override or a patch of that prototype method is unspecified: a
call the compiler inlines or calls statically does not, a member call does.
Code that must reach a JavaScript override calls through `JS.invoke`.
A constructor creates its class's own fields with their defaults, at its entry
for a root class and once `super(...)` returns for a derived one; a default the
constructor stores over before anything can see the instance is not stored.
Storing a closure into the instance (`this.onKey = (e) => handle(this, e)`)
lets no one see it, since creating a closure runs none of its body. Such a
field holds the closure from its default's place on, so the instance's keys
keep their declared order.
For a derived class, "nothing can see it" relies on the declared base chain,
whose constructors hand `this` to no one: if JavaScript code replaces a
published class's base (`Object.setPrototypeOf`), whether code that base runs
sees such a field before its first store is unspecified.
Under `--target js` (a classic script) a body moves into the class, whose code
is strict, only when strictness cannot change what it does: it makes no host
member, index or global write, `JS.set` or `JS.delete`, and reads no ambient
`this` or `arguments`. A root class whose constructor takes no parameters and
does nothing is printed without one: JavaScript's implicit constructor, with
`length` 0 either way. A class's name
read as a value is its constructor, which only such a class has; reading a
dissolved class's name as a value, or calling any class without `new`, is
refused. A generic class cannot be kept as a JavaScript class yet. Native
targets construct these classes like any other class.

An internal class may extend a host (`extern`) class. That is how a typed class
becomes a real `Error` subclass — native prototype chain, `instanceof`, `stack`
and `message` — without `JsValue` prototype ceremony:

```lilscript
extern class Error {
  string message;
  init(string message);   // the host constructor, for `super(...)` only
}

class VFileMessage extends Error {
  string reason;
  init(string reason) {
    super(reason);
    this.reason = reason;
  }
}
export constructor VFileMessage;
```

This emits `class VFileMessage extends Error{…constructor(e){super(e);…}}`. A
class with a host ancestor always stays a real named class, exported or not,
because its instances are host objects; it is never dissolved into flat data.
An extern class may declare its host constructor with `init(params);` at most
once and without parameter defaults; it is still never constructed with `new`
from LilScript. An extern class cannot extend an internal class. Host-class
inheritance is JavaScript-only: native targets refuse it with a diagnostic.

Relative imports must begin with `./` or `../` and resolve to `.lil` files.
Bare imports resolve only through a verified `lilscript.lock`. Static imports
may form cycles. Interfaces in a strongly connected component are resolved
before linking, every module is initialized once, and acyclic dependencies
retain dependency-first initialization order.

A foreign ESM edge uses `import extern`. Its local binding must be backed by a
top-level `extern` declaration in the importing LilScript module:

```lilscript
import extern { add as hostAdd, version } from "./host.ts";
extern int hostAdd(int left, int right);
extern string version;
```

The import clause supplies runtime ESM identity; the extern declaration
supplies the static LilScript contract. Aliases are allowed. Conflicting
foreign sources for one local binding and imports without a matching extern are
errors. Relative `.js`, `.mjs`, `.ts`, `.mts`, `.jsx`, and `.tsx` sources are
validated by the Lilscript graph loader. Bare ESM specifiers remain runtime
package edges.
Foreign imports are JavaScript-only and are rejected by C/native targets.
`import extern "./setup.ts";` represents a side-effect-only ESM edge and has no
binding contract.

An import's external name is ABI, while its local alias is not. JavaScript
emission may give that local a different hygienic spelling—even when identifier
mangling is disabled—and maps the matching `extern` function or global to the
same spelling. Source bindings and foreign aliases therefore cannot capture
compiler-generated runtime roots such as `Math`, `Array`, `Object`, or `Promise`;
the external import/export names themselves remain unchanged.

The compiler emits the foreign source specifier as native ESM and does not parse
the foreign language. Lilpack integrates Vite to resolve, transform, bundle,
watch, and hot-reload the complete JavaScript/TypeScript/JSX/TSX and asset graph.
The `extern` contract is Lilscript's static view of that runtime binding; Vite's
TypeScript transform does not replace Lilscript type checking at the boundary.

In an executable build, an export is an accessibility declaration rather than a
retention root. Unused imported and exported functions, types, globals, and pure
initializers remain eligible for whole-program elimination, and static module
syntax does not appear in the generated bundle.

The `js-module` target instead creates a reusable ESM boundary. Runtime exports
from each entry module are retention roots, their internal bindings remain
mangleable, and a compact named export clause maps them back to stable public
names. Struct and class names are compile-time type exports and therefore do not
produce JavaScript bindings. A program may have several entries
(`[delivery.entries]`, `--entry NAME=PATH`), checked as one module graph; one
cell exported by several entries is one identity. The default delivery writes
one optimized file per entry. A project can opt into static ESM files with
`delivery.mode = "preserve-modules"` or `"split"`; placement occurs after
whole-program optimization and writes a manifest. These imports are eager.
The dynamic expression `import("./feature")` returns a typed `Task<module>`.
`then`, `catch`, and `finally` are statically checked; contextual `auto` arrow
parameters receive the module namespace or a general `JsValue` rejection.
Split builds normalize loader-created failures to objects with stable
`specifier` and `message` fields, while user-created task rejections may carry
any non-void JavaScript value. Lazily loaded files tree-shake unreferenced
namespace exports. Lazy modules may have effects: initialization runs once, in
source dependency order, and failures remain cached. Static cycles preserve
hoisted functions and lexical initialization errors. Single-file output keeps
lazy execution inside the artifact; split and preserved output use separate
files. Dynamic module tasks are JavaScript-only. The complete delivery contract
is in
[modules-and-delivery.md](modules-and-delivery.md).

## Aggregates and classes

Struct construction is positional and follows field declaration order.

```lilscript
struct Point {
  int x;
  int y;
}

Point point = Point{10, 20};
```

A struct is a value, so the compiler may store it however it likes inside a
program. An exported function that takes or returns a struct shows JavaScript
callers a plain object, `{x: 10, y: 20}`, with the fields as own properties in
declaration order. Each call returns a fresh object. An incoming object is read
once per field when the call starts, so changing it afterwards changes nothing.
The function keeps its source name, arity and constructibility. Concrete generic
structs use their instantiated field types, including nested structs and
nullable values. `JS.assume` uses those decoders too, including nullable
struct array elements; a value snapshot reads each public field once.
Defaults preserve omission and explicit `undefined`; a rest
parameter receives copies in a fresh array. Ordinary arrays of structs are
accepted only for parameters whose body provably reads the array without
exposing its identity, changing its elements, reentering host code, suspending
or writing through another alias. Mutable collections and opaque union crossings
remain rejected where adaptation would break host sharing. These public
interface refusals are shared by build and check routes before optimization;
see the [public ABI contract](migration/s4-public-abi.md).

Concrete struct-bearing callbacks received by exported functions are adapted
when all uses only invoke them. Local aliases and nested or returned closures
may capture the callback; its wrapper remains private. Defaults, reassignment,
exceptions and development checks keep their ordinary call-time behavior.
Exposing the callback itself, observing its properties or identity, or passing
it to an unproved callee still requires a compatible public callable boundary.

Published constructors decode struct parameters in the constructor itself,
preserving class identity, `instanceof`, defaults and public arity. Prototype
methods decode incoming structs and encode returned structs. Calls from
LilScript into those constructors use the same public shapes, including
`super` calls. These are required ABI conversions, independent of optimization
effort and tactic flags. Function values crossing to host code also preserve
optional parameters, rest arrays and explicit receivers. A receiver adapter is
strict even in a classic script, so a primitive receiver is not boxed.

Classes may define fields, one `init` constructor, and methods. `this` is
available in constructor and method bodies.

```lilscript
class Vector {
  float x;
  float y;

  init(float x, float y) {
    this.x = x;
    this.y = y;
  }

  float lengthSquared() {
    return this.x * this.x + this.y * this.y;
  }
}

Vector vector = new Vector(3.0, 4.0);
```

Classes support single inheritance with static dispatch by default:

```lilscript
class Priced {
  int price;
  init(int price) { this.price = price; }
  int total(int count) { return this.price * count; }
}

class Listing extends Priced {
  int stock;
  init(int price, int stock) {
    super(price);
    this.stock = stock;
  }
}

Listing listing = new Listing(17, 4);
Priced priced = listing;
print(priced.total(2));
```

`object Name { ... }` singleton declarations have been removed (R16). Use
ordinary module exports for named operations and records for stored data.
The `object {key: value}` expression remains a JavaScript object literal.

Base fields are flattened first and inherited methods call their original
statically known function. Generic base applications such as
`class Child<T> extends Base<T>` substitute inherited member types, derived
values may upcast through the full base chain, and internal/extern inheritance
chains remain separate. A derived `init` must put `super(...)` first and call it
exactly once when the base declares a constructor. Inherited member shadowing
is rejected. A `sealed class` may introduce `virtual` methods, and a descendant
implements them with `override`. In any method or `init` of a derived class,
`super.name(...)` calls the base class's implementation of method `name` on
`this`, found from the direct base up its chain, without dispatch: an override
reaches the method it replaces (`return super.f(a) + 1;`), also from an arrow
inside the method. `super` is valid only as the receiver of such a call, not as
a value, a field read or a method value. Calling a published class's method
that way does not consult a JavaScript subclass's override of that method (the
call is a static call of the base body or JavaScript's own `super.f(...)`, as
above); a JavaScript subclass's own `super.f`
reaches the LilScript override through the prototype chain. Overrides preserve parameter/result types,
default/rest/ref positions and purity; their default expressions may differ.
Dispatch evaluates the receiver and arguments once, then executes the selected
implementation and its defaults. Later subclass declarations need not have run
before a base instance is used. Published constructor and prototype identities
remain intact. Generic receivers and methods erase type arguments while retaining
the checked base substitution and override signature. Method binders compare by
position, so their names may differ. The native target adapts concrete and boxed
callable slots when a concrete override implements a generic base contract,
including calls through a base-typed reference.

Payload matches accept applied generic classes and tagged shapes when every
alternative has a distinct nominal identity. They cannot distinguish `Box<int>`
from `Box<string>` at run time. An arm may await and capture its payload binding;
escaping closures from one evaluation share that binding, and subsequent loop
iterations receive fresh bindings. Suspension stays in the original async frame.

Structs and classes that do not escape are eligible for scalar replacement.
Class calls are statically devirtualized, including inherited calls. Crossing
`extern` materializes the boundary representation. JavaScript may use plain
locals, positional arrays, owned named objects, or a named class where identity
requires one;
the declared public/host ABI constrains boundary shape. Native C uses generated
positional value records for structs and pointer records for classes.

## Functions and callable values

Functions use type-first declarations. Parameters are also type-first.

```lilscript
int add(int left, int right) {
  return left + right;
}

auto increment = (int value) => value + 1;
```

Functions and typed arrows are first-class values. Closures share captured
local lexical bindings, so a closure may both read and reassign an outer local;
sibling closures observe the same binding. Objects and arrays referenced by a
capture remain mutable as usual. Top-level bindings are shared globals rather
than closure captures.
All paths of a non-`void` function must return a value.

Trailing parameters can provide checked expressions as defaults. The selected
callee evaluates an omitted parameter's expression in its declaration scope,
after evaluating the supplied arguments. Defaults can use earlier parameters
and captured bindings. Reference defaults allocate a fresh value on each call:

```lilscript
int scale(int value, int factor = 2) {
  return value * factor;
}

int doubled = scale(6);

int count(int[] values = [1, 2, 3]) {
  return values.length;
}

int defaultCount = count();

int apply(
  int value,
  func(int)->int transform = (int current) => current + 1
) {
  return transform(value);
}
```

Defaults cannot refer to their own parameter or a later parameter. A nullable
callback can use `null` as an omitted sentinel and narrow it before invocation.
Required parameters cannot follow defaulted parameters; a trailing rest
parameter may follow them. Default expressions are declaration metadata, not
part of function-type identity: assigning a function to another callable value
does not replace the selected function's default.

Exported JavaScript functions preserve omitted-call behavior and
`Function.length`, including the position of the first default. Native calls
carry the supplied argument count and per-argument presence when omission is
possible. Under unified absence, an absent optional argument takes the default
even when followed by another supplied argument. Native callback ABI 3 carries
that metadata without boxing ordinary scalar parameters.

Receiver literals use `(this T self, A value) => ...`; their function type is
`func(this: T, A)->R`. Invoke them as object members or with
`callback.call(receiver, value)`. A receiver is excluded from `Function.length`.
Rest parameters use `T... values` and their callable type uses `T...`; the body
receives a fresh `T[]`. Rest parameters are also excluded from `length`. Calls
to a rest parameter accept typed array spread, consumed before later arguments
are evaluated. The legacy `JS.methodN`, `JS.methodRest` and `JS.staticRest`
adapters retain their existing contracts.

### Mutable references (`ref`)

Structs are values (owner decision D1): assigning or passing one copies it.
Mutating the caller's storage takes an explicit mutable reference, marked on
both sides:

```lilscript
void bump(ref int value) {
  value += 1;
}

int count = 1;
bump(ref count);   // count is now 2
```

- The argument must be an explicit `ref` place whose type is exactly the
  parameter's: a local or top-level variable, or a field path through
  non-nullable, non-generic value structs rooted in one (`ref point.x`). Indexed
  and host-backed locations and class fields are rejected.
- A `ref` parameter has no default, cannot be captured by a closure (copy it
  into a local first), and is rejected on constructors, `async` and generator
  functions, and foreign callable contracts. Generic calls, class methods and
  union-callable boundaries also currently require value parameters.
- JavaScript needs a strict module frame: a program that passes a reference
  builds with `--target js-module` and is refused as a script (`--target js`).
  A binding exported from the root module cannot be passed by reference.
  **Until M4.5** these two refusals come from formation, without a source span.
- Native C supports references to the same places.

Parentheses disambiguate compound callable types. For example, the following
declares an array of callbacks rather than a callback returning an array:

```lilscript
(func(int)->int)[] transforms = [increment];
```

Purity is inferred for every function by interprocedural effect analysis. The
optional `pure` modifier turns that inference into a checked contract: a
declared `pure` function whose effect summary shows an observable side effect
is rejected while checking (M6.3). A declared `pure` function may still throw
or allocate. An unused call is removed (M7.2) only when it is discardable: no
observable effect, it cannot throw, and it provably terminates (D3.6). Whether
a declared `pure` asserts termination instead of needing a proof is owner
question Y4 (rule R15 in [language.md](language.md)).

```lilscript
pure int square(int value) {
  return value * value;
}

pure extern int stableHostHash(int value);
```

A declared-pure LilScript function is rejected if it can print, mutate a global,
array, struct, or class, or call code with observable effects. Calls whose result
is unused can be removed when the call has no observable effect, cannot throw
and provably terminates; a declared or inferred `pure` target alone is not
enough, because a pure function may throw.
`pure extern` is a trusted host ABI promise; violating it is a host integration
error. Dynamic `JsValue` coercions, proxy-sensitive operations, and operations
that may throw through the explicit JavaScript boundary are observable effects;
writing `pure` cannot override that analysis.

`@pool` before a function or method admits its authored string literals and
template chunks to shared constant storage, including defaults and nested
closures. Surviving equal string values share a pool entry even after inlining,
folding or removal of the original function. Dead or proved-away values need no
storage. String-array packing and data encodings cannot absorb a pinned literal.
An unknown, repeated or misplaced attribute is an error.

JavaScript honors this pin at every effort and under raw, gzip and Brotli,
including a single short literal whose sharing grows the output. It does not
require optional target compaction. `policy.tactics.string-pooling = "off"`
diagnoses a source conflict and rejects replayed pooled artifacts. Sharing adds
bindings and reads; neither raw nor compressed savings are guaranteed. Native
constant strings already use shared immutable payloads, so the same pin requires
no additional native transformation.

`@choose(family = 0)` keeps a surviving legal site's canonical JavaScript
spelling; `@choose(family = 1)` selects its proved alternative, independently of
raw/gzip/Brotli savings. Attributes precede a function or method and include its
nested closures. Source inlining and target renumbering retain the originating
pin; neighboring functions can choose differently. Dead or constant-folded-away
sites need no representation. A pin never supplies a legality proof, enables a
new ECMAScript feature in an older edition, or makes an unavailable alternative
legal. `--explain json` marks delivered pinned sites, and search does not vary
them. Explicit conflicting target assignments are rejected.

The supported regional family names are:

| Family | Alternative 1 |
|---|---|
| `conditional_values` | Assignment branches as a conditional value |
| `exit_points` | Legal early-exit statement spelling |
| `loop_fusion` | Move the proved loop tail into its update |
| `conditional_returns` | Conditional return expression |
| `logical_branches` | Logical expression/branch spelling |
| `loop_heads` | Declaration in a loop head |
| `logical_statements` | Guarded expression as a logical statement |
| `compound_assignments` | Compound assignment where the place is evaluated once |
| `quote_delimiter` | Single quotes for a string literal, even if longer |
| `receiver_alias` | Local alias for repeated reads of an initialized receiver |
| `optional_chain` | Proved optional-chain spelling, when the edition permits |
| `logical_assignment` | Proved logical assignment, when the edition permits |

All require resolved `statement-spellings` permission except `receiver_alias`,
which requires `receiver-aliases` (automatic from effort 13; explicit `on` allows
earlier use). Positive pins also require `target-compaction`. A conflicting
permission is a source diagnostic; use explicit TOML `on` to enable an otherwise
gated tactic. Canonical pins work with the tactic off. Duplicate family pins,
invalid alternatives and attributes on other declaration kinds are errors.
Native ignores these JavaScript syntax preferences.

Regional pins can increase file size and retain less compact forms; they are a
local author tradeoff, not a compression-level setting. Whole-program naming,
property allocation, declaration ordering and cross-region storage/helper
families use their existing TOML controls and are not regional family names.

```lil
@choose(conditional_returns = 0)
@choose(quote_delimiter = 1)
string label(bool enabled) {
    if (enabled) { return "yes"; }
    return "no";
}
```

```lilscript
@pool
string label(int kind) {
  if (kind == 0) {
    return "paragraph";
  }
  return "heading";
}
```

Untyped host calls must be declared explicitly:

```lilscript
extern int hostRead(int key);
```

## Statements and expressions

The v0.1 statement set is:

- variable declaration;
- expression statement;
- block;
- `if` / `else`;
- `while`;
- C-style `for`;
- JavaScript-only `for (string key in JsValue)` enumeration;
- `break` and `continue`;
- `return`.

`if` also has a value form with mandatory braces and `else`:

```lilscript
int magnitude = if (value < 0) { -value } else { value };
```

The condition is evaluated once, only the selected arm runs, branch narrowing
applies inside each arm, and the arm types must have a common type. Lowering
creates a source conditional phi; JavaScript may emit either `?:` or structured
control according to the scored representation choice.

The conditional operator `condition ? yes : no` is the same expression:
`a > 0 ? a : -a` is `if (a > 0) { a } else { -a }`. It binds below `??`, `||`
and `&&`, groups to the right (`a ? 1 : b ? 2 : 3`), and each branch is an
assignment expression, as in JavaScript. After `is T` or `as T`, a `?`
followed by an operand starts the conditional (`v is string ? 1 : 2`), while
`v is string?` with nothing after it stays the nullable type. At the start of a
statement, `name ? other = value : …` reads as the declaration `name? other =
value`; parenthesize such a branch (`ready ? (x = 1) : (y = 2);`). A statement
`ready ? start() : stop();` is an expression statement.

Assignments support `=`, `+=`, `-=`, `*=`, `/=`, `%=`, `&=`, `|=`, `^=`,
`<<=`, `>>=`, and `>>>=`. Numeric assignable locations support prefix and
postfix updates: `++value`, `--value`, `value++`, and `value--`. Prefix updates
evaluate to the new value; postfix updates evaluate to the old value. Members
and array elements are valid update targets, while literals and computed
expressions are not.

Prefix `!`, `-` and `~` (the bitwise complement of an `int`, the same
value as `x ^ -1`), postfix calls/member/index access, and the standard
arithmetic, comparison, equality, bitwise, shift, and short-circuit logical
operators are supported. Assignment is an expression and evaluates to the
assigned value.

Nullable values support lazy `value ?? fallback` and `place ??= fallback`.
Only `null` selects the fallback; falsy non-null values such as `false`, `0`,
and `""` are preserved. The left value or assignment place is evaluated once,
and `??=` accepts only a fallback assignable to the nullable target. Applying
either operator to a statically non-nullable left operand is rejected.

Nullable data receivers also support `value?.field` and `value?.[index]`. An
absent receiver produces `null`; the index expression is not evaluated on that
path. Combining either form with `??` is lowered as one branch, so no
intermediate nullable value or second test is required. Optional method calls
are deliberately rejected until their receiver binding, argument laziness, and
portable native-call semantics are implemented.

## Standard library surface

Arrays provide typed `length`, `map`, `filter`, `reduce`, `forEach`, `push`,
`pop`, `indexOf`, `includes`, `join`, `some`, `every`, `findIndex`, `concat`,
`slice`, `splice`, `fill`, `copyWithin`, and `reverse`. Callback methods snapshot the receiver length when the call begins, so
elements appended by a callback are not visited by that call. Reads of existing
future elements remain live, matching JavaScript's dense-array iteration
behavior. `indexOf` uses strict equality; `includes` uses SameValueZero, so it
finds `NaN`. As with Map keys and Set elements, their element type must have a
portable identity contract: value structs and unconstrained type parameters
are rejected. Use `findIndex` with an explicit field comparison for structs.
`includes` accepts a normalized negative starting index. `some` and
`every` short circuit, while `findIndex` returns the first matching index or
`-1`. `join(separator = ",")` is portable for integer, string, boolean, null,
nullable, and matching union elements; float and nominal-element joins are
rejected because native formatting cannot promise JavaScript's exact text.
`slice(start = 0, end = length)`
returns a shallow copy and accepts negative indices. `splice(start, deleteCount)`
removes `deleteCount` elements beginning at `start` (negative `start` counts from the end)
and returns an array of the removed elements. `fill(value)`, `copyWithin`, and
`reverse` mutate in place and return the receiver. `concat` produces a new
same-element-type array. Strings provide UTF-16 code-unit `length`,
`charCodeAt`, and `charAt`, plus `includes`, `startsWith`, `endsWith`,
`indexOf`, `lastIndexOf`, `repeat`, `toUpperCase`, `toLowerCase`, `trim`,
`trimStart`, `trimEnd`, `search(regex)`, `slice(start, end?)`,
`replace(regex, replacement)`, `split(separator)`, and `codePointLength()`
(Unicode scalar count; JavaScript emits `[...s].length`). Both targets
implement a string as UTF-16 code units: JavaScript natively, and native C as a
length plus a `uint16_t` array. Indexing, `length`, comparison and lone
surrogates therefore agree across targets. `print` writes UTF-8 and replaces a
lone surrogate with U+FFFD, as Node does.
Under the compatibility default `[language] char_code_at = "legacy"`,
`charCodeAt` returns `0` for an out-of-range index. Selecting `"number"` gives
its number/NaN result on JavaScript and native; `| 0` explicitly retains the old
integer result. `codeUnitAt` retains its in-range precondition. `charAt` returns
an empty string out of range, otherwise a one-code-unit string. Qualified port
adoption precedes changing the compatibility default.
`Regex` provides `test`, `exec`, readable flag/source metadata, and mutable
`lastIndex`. Calls are statically checked
and are intrinsic operations; they are not untyped JavaScript
dispatch.

Non-mutating typed array, string, and `Math` operations are pure LilScript
language operations, even when JavaScript output uses a compact built-in
spelling. Their behavior is derived from the receiver's static type rather than
from `JsValue` dispatch. Array and typed-array mutators still carry their precise
receiver-mutation effect, and effectful callbacks remain effectful.

Every core typed-array view provides checked same-kind `set(source, offset =
0)`, plus fluent `fill(value, start = 0, end = length)` and
`copyWithin(target, start, end = length)`. Overlapping source and destination
ranges use snapshot/memmove semantics on every target. Cross-kind `set` is
rejected until an element-wise conversion contract is implemented.

Integers provide `toString(radix = 10)` for signed output and
`toUnsignedString(radix = 10)` for the unsigned 32-bit bit pattern. Radices from
2 through 36 are supported identically by JavaScript and native targets.

Floats provide optimizer-known `abs()`, `floor()`, `ceil()`, `round()`,
`sqrt()`, `sin()`, `cos()`, `acos()`, `exp()`, `log()`, `tan()`,
`atan2(other)`, `hypot(other)`, `min(other)`, and `max(other)` methods.
`toInt()` applies JavaScript `ToInt32` conversion. These lower to compact
JavaScript operators or `Math` operations and equivalent native C operations.

Maps provide `size`, `get`, `set`, `has`, `delete`, and `clear`. Sets provide
`size`, `add`, `has`, `delete`, and `clear`. `set` and `add` return their
receiver for chaining. Binary-memory operations are the typed intrinsics listed
in the Types section rather than arbitrary JavaScript property dispatch.

String `+` accepts strings, numbers, and booleans. Template strings evaluate
embedded expressions left to right and apply the same string conversion rules.

The `print(value)` intrinsic is the portable observable-output operation used
by examples and cross-target equivalence tests. It is a program effect: no
configuration strips it (`strip_debug` and `strip_console_calls` strip only
host logging calls; see [configuration](configuration.md)).

## Compiler conformance

This contract defines behavior, not a required optimization pass list. Every
effort level, and the formation-only lane with every optional transformation
vetoed, must preserve these semantics. Target-specific
representations and target contractions may differ only where this contract and
the selected boundary permit them.

The implemented pipeline is documented in
[current architecture](knowledge/compilation/current-architecture.md), and the
architecture it is moving to, including what the compiler learns from Closure
ADVANCED, in [future-architecture.md](migration/plan.md). Project-wide
completion criteria and current state live in the
[migration plan](migration/index.md) and [current status](current-status.md),
not in the language semantics contract. The clauses marked **Until M…** are the
ones the compiler does not yet implement.
