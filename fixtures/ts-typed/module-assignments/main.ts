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

// `export =` of a const: a default import is the const, a named import one
// of its members, also through a module re-assigning it.
import path from "path";
import nodePath from "node:path";
import { join } from "node:path";
import eventsDefault from "./events";
path.join("a");
nodePath.sep;
join("a");
eventsDefault.defaultMaxListeners;

// A module with neither a default nor `export =`: a default import is its
// namespace (a synthetic default).
import fs from "fs";
import nodeFs from "node:fs";
import { default as fsDefault } from "fs";
fs.existsSync("a");
nodeFs.existsSync("a");
fsDefault.existsSync("a");

// An exported const merged with an exported types-only namespace (and a
// type) is the const, in a module and in an ambient module.
import { Component } from "./components";
import { Widget } from "widgets";
Component("div").tag;
Widget(1).size;
