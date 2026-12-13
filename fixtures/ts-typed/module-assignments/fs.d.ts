declare module "fs" {
  export function existsSync (path: string): boolean;
}
declare module "node:fs" {
  export * from "fs";
}
