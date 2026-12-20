import { Square, Tools, type Shape } from "./shapes";
const shape: Shape = new Square();
shape.area();
Tools.tally();
const { area } = new Square();
new Square()["area"]();
