//! Run in a fresh process so the first insertion and its attribution are observable.
use krustdb_engine::{Domain, Sym};
use std::{sync::Barrier, thread};

#[test]
fn missing_enum_indices_share_one_lazily_admitted_null() {
    let a = Sym::new("A");
    let domain = Domain::symbols(Sym::new("domain"), vec![a]);
    assert_eq!(domain.resolve(0), a);
    assert_eq!(Sym::try_intern(b"", 0, 0), None);
    let before = Sym::spelling_usage();
    let start = Barrier::new(4);
    thread::scope(|s| {
        for index in [i32::MIN, -1, 1, i32::MAX] {
            let (start, domain) = (&start, &domain);
            s.spawn(move || {
                start.wait();
                let null = domain.resolve(index);
                assert!(null.is_null());
                assert_eq!(Sym::try_intern(b"", 0, 0), Some(null));
                assert_eq!(Sym::new(""), null);
            });
        }
    });
    let after = Sym::spelling_usage();
    assert_eq!(after[0].count, before[0].count + 1);
    assert_eq!(after[0].bytes, before[0].bytes);
    assert_eq!(after[1..], before[1..]);
    assert_eq!(Sym::try_intern(b"new name", 0, 0), None);
}
