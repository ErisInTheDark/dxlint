fn shapes(x: S, t: (u8, (u8, u8)), v: Vec<Vec<u8>>) -> Result<<T as A>::B, E> {
    if x == S {}
    match x { S { a } => {} }
    for i in 0.. {}
    let s = S { a: 1 };
    let c = 'a';
    let r: &'a str = r#"a"b"#;
    let r2 = r##"x"#y"##;
    /* outer /* nested */ still a comment */
    let m = 1.max(2) + t.1.0 as u32;
    let f = 0.;
    let k = |y| y | 1;
    if let Some(z) = v.first() && z.is_empty() {}
    while let Some(w) = { next() } {}
    unsafe { buffer() }.len = 1;
    call(#[cfg(a)] 1, 2);
    let e = matches!(x, Some(_) | None);
    quote! { #x };
    sub! { let q = 1; q };
    let doubled = v.map(const |x| x * 2);
    let fixed = const { 1 };
    super let kept = 2;
}

macro_rules! wrapped {
    ($x:expr) => { $crate::wrap($x, $($rest),*) };
    ($($t:tt)*) => { not rust @@ };
}

pub impl(self) trait Sealed {
    final fn share(&self, f: impl for<'a> [const] FnOnce(&'a u8)) { f(const || 1) }
}
