import { make } from "bundle";
import { component, type Extensions } from "plain";

declare module "bundle" {
	export interface Extensions {
		b: string;
	}
}
declare module "plain" {
	export interface Extensions {
		b: string;
	}
	export interface Component {
		d: string;
	}
}

declare const extensions: Extensions;
export const fromBundle = make().b;
export const ownMember = make().z;
export const fromPlain = component.b;
export const direct = component.d;
export const imported = extensions.b;
