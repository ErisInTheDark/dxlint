// Types of esbuild.mjs. esbuild's own shapes are written out rather than
// imported, so projects without esbuild installed still typecheck this file.

/** A transform problem as an esbuild message (`PartialMessage`). */
export interface DxlintMessage {
	text: string;
	location: { file: string; line: number; column: number; length: number; lineText: string };
}

/**
 * A mapped file: TypeScript `contents` with an inline source map, or the
 * transform's problems as `errors` and no `contents`.
 */
export type DxlintMapResult = { contents: string; errors: [] } | { contents?: undefined; errors: DxlintMessage[] };

export interface DxlintMapper {
	/** Maps one file's content through its project's `.dx` transforms. */
	transform(fileName: string, content: string): Promise<DxlintMapResult>;
	/** Ends this mapper; the shared `dxlint map` stops when the last one closes. */
	close(): void;
}

export interface DxlintTransformOptions {
	/** Files to map; by default `.wts`. */
	filter?: RegExp;
	/**
	 * A file's content as the build should see it (an editor buffer, another
	 * checkout's view); by default the disk's.
	 */
	readFile?: (path: string) => string | Uint8Array | Promise<string | Uint8Array>;
}

/** The part of esbuild's `PluginBuild` the plugin uses. */
interface DxlintPluginBuild {
	onLoad(
		options: { filter: RegExp },
		callback: (args: { path: string }) => Promise<{ contents: string; loader: "ts"; resolveDir: string } | { errors: DxlintMessage[] }>,
	): void;
	onDispose(callback: () => void): void;
}

/**
 * The project's `.dx` transforms as a function, for builds whose own `onLoad`
 * does more with a file. Every open mapper shares one long-lived `dxlint map`,
 * started on first use and ended when the last one closes; it maps each file
 * on its own and picks up `.dx` edits, so any number of builds may use it.
 */
export function dxlintMapper(): DxlintMapper;

/** An esbuild plugin mapping matched files through the project's `.dx` transforms. */
export function dxlintTransform(options?: DxlintTransformOptions): { name: string; setup(build: DxlintPluginBuild): void };
