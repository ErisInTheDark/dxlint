interface Bridge { call(name: string): string }
declare global {
  var bridge: Bridge;
}

bridge.call("y");
globalThis.bridge.call("z");

export {};
