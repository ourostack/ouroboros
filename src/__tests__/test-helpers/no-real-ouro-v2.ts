// Unit tests run on Macs where real agents run on ouro-v2, and one that gives `ouro stop` or `ouro up` no stand-in must
// not stop or start them. This sets the switch src/heart/daemon/v2-lifecycle.ts reads, without importing that module, so
// each test file's mocks still apply to it.
;(globalThis as Record<symbol, unknown>)[Symbol.for("ouro.test.noRealOuroV2")] = true
