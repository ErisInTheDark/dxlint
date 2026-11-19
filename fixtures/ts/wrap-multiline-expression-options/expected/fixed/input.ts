declare const list: number[];
declare const loaded: boolean, failed: boolean, ok: boolean;
declare function take(...values: unknown[]): void;

// one line break: under minLineBreaks 2, silent
const ready = loaded
	&& ok;
take(list
	.map(value => value), 1);
// two line breaks: reported
const busy = (loaded
	&& !failed
	&& ok
);
// arrows "around": the whole arrow wraps, so its body stays the arrow's
take((values => values
	.map(value => value)
	.filter(value => value > 1)
), 1);
take(1, ((values: number[]) =>
	values
		.map(value => value)
), 2);
