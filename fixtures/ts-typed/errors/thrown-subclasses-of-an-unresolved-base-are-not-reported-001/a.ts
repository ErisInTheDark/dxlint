export class CheckpointError extends Error {
	constructor (message: string) {
		super(message)
	}
}

class Later extends CheckpointError {}

export function decode (at: number): number {
	if (at < 0)
		throw new CheckpointError('negative')
	if (at > 9)
		throw new Later('big')
	throw 'text'
}
