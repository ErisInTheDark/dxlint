interface Option { x: number }
function Option(): Option { return { x: 1 }; }
namespace Option {
	export interface Part { y: number }
}
export default Option;
