//! Run in its own process so a large interner cannot change other tests.
use krustdb_engine::{Database, Session, Sym, Value};

#[test]
fn high_symbol_ids_keep_null_lexical_order_and_stable_ties() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for i in 0..265_000 {
        Sym::new(&format!("unrelated_{i}"));
    }
    let mut q = |text: &str| db.evaluate(&mut s, text).unwrap_or_else(|e| panic!("{text}: {e}"));
    q("n:40000;t:([]idx:til n;sym:n#`zz`aa``zz;v:n#1 2 3 4;px:n#1 2 3 4f;g:n#1 2 1 2)");
    for src in [
        "(exec sum v by sym from t)~(``aa`zz!30000 20000 50000)",
        "(exec avg px by sym from t)~(``aa`zz!3 2 2.5)",
        "(exec sum v by sym from t where v>1)~(``aa`zz!30000 20000 40000)",
        "(iasc t`sym)~((2+4*til 10000),(1+4*til 10000),where (t`sym)=`zz)",
        "(idesc t`sym)~((where (t`sym)=`zz),(1+4*til 10000),2+4*til 10000)",
        "((`sym`g xasc t)`idx)~((2+4*til 10000),(1+4*til 10000),(4*til 10000),3+4*til 10000)",
        "(0!select vol:sum v by sym,g from t)~([]sym:``aa`zz`zz;g:1 2 1 2;vol:30000 20000 10000 40000)",
    ] {
        assert_eq!(q(src), Value::Bool(true), "{src}");
    }
}
