declare class EventEmitter {
  listeners (): number;
}
declare namespace EventEmitter {
  export { EventEmitter as EventEmitter };
  export const defaultMaxListeners: number;
}
export = EventEmitter;
