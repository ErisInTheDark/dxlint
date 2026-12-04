type Uuid = `${string}-${string}`;
type Url = `${bigint}` | `${bigint}.${bigint}`;
declare const text: string, count: number, extra: number | undefined;
declare const id: `${bigint}`;
declare const numeric: `${number}`;
declare const pair: `${number}-${number}`;
declare function takeUuid(uuid: Uuid): void;
declare function takeNumber(value: `${number}`): void;
declare function takeBigint(value: `${bigint}`): void;
declare function takeText(value: `${string}`): void;
declare function takeDash(value: `${number}-${string}`): void;

// tsc rejects these without the assertion: kept.
takeUuid(text as Uuid);
export const url = (extra === undefined ? `${count}` : `${count}.${extra}`) as Url;
takeNumber(id as `${number}`);
takeBigint(numeric as `${bigint}`);
takeUuid("ab" as Uuid);
takeBigint("1.5" as `${bigint}`);
takeNumber(pair as `${number}`);

// tsc accepts these without the assertion: reported.
takeUuid("a-b");
takeText(text);
takeNumber("1.5");
takeBigint("0x1F");
takeNumber(" 2 ");
takeDash(pair);
takeUuid(pair);
export const same = text;
export const reduced = text;
