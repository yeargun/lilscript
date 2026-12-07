// Probe of tests/cases/formation/super_member.lil: a JavaScript subclass's
// overrides do not redirect the LilScript `super` calls, its own `super.update`
// reaches the LilScript override, and a plain base instance runs the base body.
export default function probe(m) {
  const { Node, Group, Light } = m;
  class Js extends Light { update(by) { return super.update(by) + 1000; } twice() { return -1; } }
  const js = new Js(1);
  console.log([
    js.update(2), js.both(3), js.x, new Node(1).update(4), new Group(2).update(1),
    Node.prototype.update.length, Object.hasOwn(Group.prototype, "update"),
    Light.prototype.update.call(new Node(5), 1),
  ].join(":"));
}
