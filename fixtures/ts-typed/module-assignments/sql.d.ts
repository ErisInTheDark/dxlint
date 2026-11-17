interface Query {
  text: string;
}
type sql = Query;
declare function sql (segments: TemplateStringsArray, ...values: unknown[]): sql;
declare namespace sql {
  function raw (text: string): sql;
}
export default sql;
