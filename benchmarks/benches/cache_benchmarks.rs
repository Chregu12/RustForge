//! Cache operations on rf-cache's serialized in-process MemoryCache.

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rf_cache::{Cache, MemoryCache};
use std::time::{Duration, Instant};
use tokio::{runtime::Runtime, task::JoinSet};

const TTL: Duration = Duration::from_secs(3600);

fn keys(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("key-{index}")).collect()
}

async fn populate(cache: &MemoryCache, keys: &[String], value: &[u8]) {
    for key in keys {
        cache.set(key, &value, TTL).await.unwrap();
    }
}

fn benchmark_get_set_delete(c: &mut Criterion, runtime: &Runtime) {
    let cache = MemoryCache::new();
    let payload = vec![42_u8; 100];
    runtime
        .block_on(cache.set("present", &payload, TTL))
        .unwrap();

    let mut read = c.benchmark_group("cache/get");
    for (label, key, expected) in [("hit", "present", Some(&payload)), ("miss", "absent", None)] {
        read.bench_function(label, |b| {
            b.to_async(runtime).iter(|| async {
                let value = cache.get::<Vec<u8>>(black_box(key)).await.unwrap();
                assert_eq!(value.as_ref(), expected);
                black_box(value);
            });
        });
    }
    read.finish();

    let mut write = c.benchmark_group("cache/set");
    for len in [100, 1024, 10_240, 102_400] {
        write.throughput(Throughput::Bytes(len as u64));
        write.bench_with_input(BenchmarkId::new("value_size", len), &len, |b, &len| {
            let value = vec![42_u8; len];
            b.to_async(runtime).iter(|| async {
                cache.set("value", black_box(&value), TTL).await.unwrap();
            });
            assert_eq!(
                runtime.block_on(cache.get::<Vec<u8>>("value")).unwrap(),
                Some(value)
            );
        });
    }
    write.finish();

    c.bench_function("cache/delete", |b| {
        b.to_async(runtime).iter_custom(|iterations| {
            let (cache, payload) = (&cache, &payload);
            async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    cache.set("delete", payload, TTL).await.unwrap();
                    let start = Instant::now();
                    cache.delete("delete").await.unwrap();
                    elapsed += start.elapsed();

                    assert!(!cache.exists("delete").await.unwrap());
                }
                elapsed
            }
        });
    });
}

fn benchmark_reads(c: &mut Criterion, runtime: &Runtime) {
    let mut group = c.benchmark_group("cache/concurrent");

    for readers in [10, 50, 100] {
        group.throughput(Throughput::Elements(readers * 10));
        group.bench_function(BenchmarkId::new("readers", readers), |b| {
            let cache = MemoryCache::new();
            let keys = keys(10);
            runtime.block_on(populate(&cache, &keys, &[42; 100]));
            b.to_async(runtime).iter(|| async {
                let mut tasks = JoinSet::new();
                for _ in 0..readers {
                    let cache = cache.clone();
                    let keys = keys.clone();
                    tasks.spawn(async move {
                        for key in keys {
                            let value = cache.get::<Vec<u8>>(&key).await.unwrap().unwrap();
                            assert_eq!(value.as_slice(), [42; 100]);
                            black_box(value);
                        }
                    });
                }
                while let Some(task) = tasks.join_next().await {
                    task.unwrap();
                }
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("cache/hit_rate");
    let keys = keys(100);
    group.throughput(Throughput::Elements(keys.len() as u64));
    for hits in [90, 50] {
        group.bench_function(format!("{hits}_percent_hit"), |b| {
            let cache = MemoryCache::new();
            runtime.block_on(populate(&cache, &keys[..hits], &[42; 100]));
            b.to_async(runtime).iter(|| async {
                let mut found = 0;
                for key in &keys {
                    let value = cache.get::<Vec<u8>>(key).await.unwrap();
                    found += usize::from(black_box(value).is_some());
                }
                assert_eq!(found, hits);
            });
        });
    }
    group.finish();
}

fn benchmark_batches(c: &mut Criterion, runtime: &Runtime) {
    let mut group = c.benchmark_group("cache/bulk");
    for count in [100, 1000, 10_000] {
        let keys = keys(count);
        let names: Vec<_> = keys.iter().map(String::as_str).collect();
        let value = vec![42_u8; 100];
        let items: Vec<_> = names.iter().map(|&key| (key, &value)).collect();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new("set_many", count), |b| {
            let cache = MemoryCache::new();
            b.to_async(runtime).iter_custom(|iterations| {
                let (cache, items, names) = (&cache, &items, &names);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        cache.set_many(items, TTL).await.unwrap();
                        elapsed += start.elapsed();

                        assert!(cache.exists(names[count - 1]).await.unwrap());
                        cache.flush().await.unwrap();
                    }
                    elapsed
                }
            });
        });
        group.bench_function(BenchmarkId::new("get_many", count), |b| {
            let cache = MemoryCache::new();
            runtime.block_on(cache.set_many(&items, TTL)).unwrap();
            b.to_async(runtime).iter(|| async {
                let values = cache.get_many::<Vec<u8>>(&names).await.unwrap();
                assert_eq!(values.len(), count);
                assert_eq!(values[names[0]], value);
                black_box(values);
            });
        });
    }
    group.finish();

    let mut group = c.benchmark_group("cache/fill");
    for (label, count, len) in [("small_values", 1000, 100), ("large_values", 100, 102_400)] {
        let cache = MemoryCache::new();
        let keys = keys(count);
        let value = vec![42_u8; len];
        group.throughput(Throughput::Bytes((count * len) as u64));
        group.bench_function(label, |b| {
            b.to_async(runtime).iter_custom(|iterations| {
                let (cache, keys, value) = (&cache, &keys, &value);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        populate(cache, keys, value).await;
                        elapsed += start.elapsed();

                        assert!(cache.exists(&keys[count - 1]).await.unwrap());
                        cache.flush().await.unwrap();
                    }
                    elapsed
                }
            });
        });
    }
    group.finish();
}

fn benchmark_cache(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    benchmark_get_set_delete(c, &runtime);
    benchmark_reads(c, &runtime);
    benchmark_batches(c, &runtime);
    c.bench_function("cache/eviction/expire_on_read", |b| {
        let cache = MemoryCache::new();
        b.to_async(&runtime).iter_custom(|iterations| {
            let cache = &cache;
            async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    cache.set("expired", &42_u64, Duration::ZERO).await.unwrap();
                    while cache.exists("expired").await.unwrap() {
                        std::hint::spin_loop();
                    }
                    let start = Instant::now();
                    let item = cache.get::<u64>("expired").await.unwrap();
                    elapsed += start.elapsed();

                    assert!(item.is_none());
                    assert!(!cache.exists("expired").await.unwrap());
                }
                elapsed
            }
        });
    });
}

criterion_group!(benches, benchmark_cache);
criterion_main!(benches);
