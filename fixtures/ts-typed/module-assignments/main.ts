import plain = require("./plain");
import events = require("./events");
import { EventEmitter } from "./events";
import { Readable } from "./stream";
import { sql } from "./database";

// A module without `export =` imports whole as its namespace.
plain.value;
plain.parse("x");

// `export =` of a class merged with a namespace.
events.EventEmitter;
events.defaultMaxListeners;
EventEmitter;
class Emitter extends events.EventEmitter {
  own (): number { return 1; }
}
declare const emitter: Emitter;
emitter.listeners();
emitter.own();

declare const readable: Readable;
readable.read();
readable.destroyed;
readable.pipe();

// A function merged with a namespace and a type, re-exported as default.
sql`select`.text;
sql.raw("x").text;

// A namespace merged into a class inside a module.
declare class Local { own (): number }
declare namespace Local { function make (): string }
Local.make();

// A package without declarations reads its `@types` package.
import { typedValue } from "untyped";
typedValue;
