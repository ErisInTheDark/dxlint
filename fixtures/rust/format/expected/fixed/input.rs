use std::collections::{ HashMap, hash_map::Entry };
use std::fmt::{ self, Debug };

#[derive(Debug)]
struct Point { x: u8, y: u8 }

fn add (a: u8, b: u8) -> u8 {
    let v = [ 1, 2 ];
    let s = "a  ,b :c";
    let w = v[0] + a;
    let z = add(a, b);
    let f = |n| n + 1;
    let r = &v;
    let q = std::mem::take(&mut 1);
    let k = Point { x: 1, y: 2 };
    if (a>b) { return 0 }
    let ok: Option<u8> = None;
    let i = vec![1, 2];
    quote! { a  ,b };
    m.call(x);

    z
}

fn tight<T> (x: T) -> Box<dyn Fn (u8) -> u8> {
    x
}
