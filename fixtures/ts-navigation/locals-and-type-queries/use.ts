import { random } from "./random";
function twice(count: number) {
  const total = count + count;
  return total;
}
type Random = typeof random;
twice(random.next);
