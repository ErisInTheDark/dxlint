export namespace Settings {
  // Other files may assign `Settings.batch = 2`: never reported.
  export let batch = 1;
  // Not visible outside the namespace: reported.
  let local = 2;
  console.log(local);
}

namespace Inner {
  export let other = 1;
}

// Importers can't assign an ES module export: reported.
export let moduleLevel = 1;
console.log(Inner, moduleLevel);
