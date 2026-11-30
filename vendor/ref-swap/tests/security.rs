#![cfg(not(loom))]

use ref_swap::{OptionRefSwap, RefSwap};
use std::sync::atomic::Ordering::SeqCst;

#[test]
fn optional_into_inner_preserves_none_and_some() {
    assert_eq!(OptionRefSwap::<u32>::new(None).into_inner(), None);
    let value = 42;
    assert!(std::ptr::eq(
        OptionRefSwap::new(Some(&value)).into_inner().unwrap(),
        &value
    ));
}

#[test]
fn update_success_and_abort_preserve_previous_value() {
    let (a, b) = (1, 2);
    let swap = RefSwap::new(&a);
    assert_eq!(swap.try_update(SeqCst, SeqCst, |_| Some(&b)), Ok(&a));
    assert_eq!(swap.load(SeqCst), &b);
    assert_eq!(swap.try_update(SeqCst, SeqCst, |_| None), Err(&b));
    assert_eq!(swap.load(SeqCst), &b);

    let swap = OptionRefSwap::new(None);
    assert_eq!(swap.try_update(SeqCst, SeqCst, |_| Some(Some(&a))), Ok(None));
    assert_eq!(swap.try_update(SeqCst, SeqCst, |_| None), Err(Some(&a)));
    assert_eq!(swap.load(SeqCst), Some(&a));
    assert_eq!(swap.try_update(SeqCst, SeqCst, |_| Some(None)), Ok(Some(&a)));
    assert_eq!(swap.into_inner(), None);
}
