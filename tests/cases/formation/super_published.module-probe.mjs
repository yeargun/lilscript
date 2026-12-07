// Probe of tests/cases/formation/super_published.lil: a JavaScript subclass
// calls the LilScript override through its own `super.f`.
export default function probe(m) {
  const { Base, Derived, viaBase } = m;
  class Js extends Derived { f(a) { return super.f(a) + 1000; } }
  const js = new Js(1);
  // `super.plain` in `both` is the base body, whatever a JavaScript subclass overrides.
  console.log([js.f(2), new Derived(1).both(3), viaBase(new Base(1), 2), Derived.prototype.f.length,
    new (class extends Derived { plain() { return -1000; } })(1).both(3)].join(":"));
}
