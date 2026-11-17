import { EventEmitter } from "./events";
declare class internal extends EventEmitter {
  pipe (): number;
}
declare namespace internal {
  class Stream extends internal {
    destroyed: boolean;
  }
  class Readable extends Stream {
    read (): string;
  }
}
export = internal;
