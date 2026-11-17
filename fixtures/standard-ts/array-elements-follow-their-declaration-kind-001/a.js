const [_value] = source; const _other = 1; function run([_arg]) {} run(source); try {} catch ([_error]) {}
function walk([_skipped, kept], [key, value]) { return kept + value; } walk(source, source);
