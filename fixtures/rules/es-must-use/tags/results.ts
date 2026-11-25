/** @mustUse a failed load must be shown to the player */
export class Failed {
  constructor(readonly reason: string) {}
}

export function load(id: string): number | Failed {
  return id === "" ? new Failed("empty") : 1;
}

/** @mustUse */
export function reserve(): number | undefined {
  return undefined;
}
