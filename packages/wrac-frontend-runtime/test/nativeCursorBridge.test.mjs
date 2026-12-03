import assert from "node:assert/strict";
import test from "node:test";
import { installNativeCursorBridge } from "../src/nativeCursorBridge.ts";

// The handler filters with `instanceof MouseEvent`, which Node does not provide.
class FakeMouseEvent {
  constructor(type, clientX, clientY) {
    this.type = type;
    this.clientX = clientX;
    this.clientY = clientY;
  }
}

function setup(t) {
  const listeners = new Map();
  const target = {
    addEventListener: (type, listener) => listeners.set(type, listener),
    removeEventListener: (type) => listeners.delete(type),
  };
  let hitElement = null;
  const globals = {
    MouseEvent: FakeMouseEvent,
    document: { ...target, elementFromPoint: () => hitElement },
    window: { ...target, getComputedStyle: (element) => element },
  };
  const saved = Object.keys(globals).map((key) => [
    key,
    Object.getOwnPropertyDescriptor(globalThis, key),
  ]);
  for (const [key, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, key, { value, configurable: true });
  }
  t.after(() => {
    for (const [key, descriptor] of saved) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  });
  const intents = [];
  installNativeCursorBridge({
    context: {},
    shouldEnable: () => true,
    runtime: {
      applyNativeCursor: async (intent) => {
        intents.push(intent);
      },
    },
  });
  return {
    intents,
    fire(type, cursor) {
      hitElement = cursor ? { cursor } : null;
      listeners.get(type)(new FakeMouseEvent(type, 0, 0));
    },
  };
}

test("leaving the viewport does not hide the native cursor", (t) => {
  const { intents, fire } = setup(t);
  fire("pointermove", "ns-resize");
  // A captured drag keeps reporting moves outside the viewport, and WebKit
  // dispatches a pointerover after release, following the mouseleave reset.
  fire("pointermove", null);
  fire("pointerout", null);
  fire("mouseleave", null);
  fire("pointerover", null);
  assert.deepEqual(intents, ["ns-resize", "arrow"]);
});

test("an explicit CSS cursor of none still hides the native cursor", (t) => {
  const { intents, fire } = setup(t);
  fire("pointermove", "none");
  assert.deepEqual(intents, ["none"]);
});
