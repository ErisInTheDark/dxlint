export interface Shape { area(): number }
export class Square implements Shape { area() { return 1; } }
export class Tools { static tally() { return 2; } }
