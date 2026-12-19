interface Ev { x: number }
interface Events { k1: Ev; k2: Ev; k3: Ev; k4: Ev; k5: Ev; k6: Ev; k7: Ev; k8: Ev; k9: Ev; k10: Ev; k11: Ev; k12: Ev; k13: Ev; k14: Ev; k15: Ev; k16: Ev; k17: Ev; k18: Ev; k19: Ev; k20: Ev; k21: Ev; k22: Ev; k23: Ev; k24: Ev; k25: Ev; k26: Ev; k27: Ev; k28: Ev; k29: Ev; k30: Ev; k31: Ev; k32: Ev; k33: Ev; k34: Ev; k35: Ev; k36: Ev; k37: Ev; k38: Ev; k39: Ev; k40: Ev; k41: Ev; k42: Ev; k43: Ev; k44: Ev; k45: Ev; k46: Ev; k47: Ev; k48: Ev; k49: Ev; k50: Ev; k51: Ev; k52: Ev; k53: Ev; k54: Ev; k55: Ev; k56: Ev; k57: Ev; k58: Ev; k59: Ev; k60: Ev; k61: Ev; k62: Ev; k63: Ev; k64: Ev; k65: Ev; k66: Ev; k67: Ev; k68: Ev; k69: Ev; k70: Ev; k71: Ev; k72: Ev; k73: Ev; k74: Ev; k75: Ev; k76: Ev; k77: Ev; k78: Ev; k79: Ev; k80: Ev; k81: Ev; k82: Ev; k83: Ev; k84: Ev; k85: Ev; k86: Ev; k87: Ev; k88: Ev; k89: Ev; k90: Ev; k91: Ev; k92: Ev; k93: Ev; k94: Ev; k95: Ev; k96: Ev; k97: Ev; k98: Ev; k99: Ev; k100: Ev; }
type On<H, M> = { [K in keyof M & string]: (listener: (event: M[K]) => void) => H };
declare class Host {
	get on(): On<this, Events>;
}
declare const host: Host;
declare const keys: keyof Events & string;
const back = host.on.k42(event => event.x);
