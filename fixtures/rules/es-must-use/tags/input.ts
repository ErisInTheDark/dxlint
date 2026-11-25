import { Failed, load, reserve } from "./results";

/** @mustUse */
class Handle {}
class Derived extends Handle {}

/** @mustUse an ignored ticket leaks its slot */
interface Ticket {
  id: number;
}
declare function ticket(): Ticket;

/** Not tagged. */
class Plain {}
function plain(): Plain {
  return new Plain();
}

/** @mustUse */
function local(): string {
  return "";
}

class Store {
  /** @mustUse */
  take(): number {
    return 1;
  }
  peek(): number {
    return 1;
  }
}
declare const store: Store;
declare const flag: boolean;

async function later(): Promise<Failed> {
  return new Failed("later");
}

async function run() {
  // reported
  load("a");
  reserve();
  new Handle();
  new Derived();
  ticket();
  local();
  store.take();
  await later();
  flag && load("b");
  flag ? load("c") : plain();
  (load("d"));

  // used, or dropped on purpose
  const kept = load("e");
  void load("f");
  take(load("g"));
  load("h") || plain();
  plain();
  store.peek();
  later();
  await pending;
  return load("i");
}
declare function take(value: unknown): void;
declare const pending: Promise<number>;
