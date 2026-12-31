use criterion::{Criterion, criterion_group, criterion_main};
use flint_storage::History;
use std::{hint::black_box, path::Path};

fn recent_history(c: &mut Criterion) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/HeavyDB-v1");
    let history = History::read_only(&root)
        .expect("generate target/HeavyDB-v1 first (see benches/README.md)");
    let page = history.page("heavy-v1", None, 50).expect("load HeavyDB-v1");
    assert_eq!(page.len(), 50);
    assert_eq!((page[0].number, page[49].number), (2000, 1951));
    assert_eq!(page.iter().map(|t| t.artifacts.len()).sum::<usize>(), 3);
    c.bench_function("HeavyDB-v1/recent-50", |b| {
        b.iter(|| {
            black_box(
                history
                    .page(black_box("heavy-v1"), None, 50)
                    .expect("read 50 turns"),
            )
        })
    });
}

criterion_group!(benches, recent_history);
criterion_main!(benches);
