//! How long `parse_yaml` takes on a typical config and on the shapes that stress it.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use hydrust::parse_yaml;
use std::fmt::Write;
use std::hint::black_box;

const TYPICAL: &str = r#"# @package _global_
defaults:
  - _self_
  - db: mysql
  - override hydra/launcher: joblib

seed: 42
data_dir: ${oc.env:DATA_DIR}

model:
  _target_: myproject.models.Transformer
  hidden_size: 256
  dropout: 0.1
  layers: [64, 128, 256]
  encoder:
    _target_: myproject.models.Encoder
    num_heads: 8
    activation: gelu  # hydrust: ignore[unknown-argument]
  head:
    _target_: myproject.models.Head
    num_classes: ???

optimizer:
  _target_: torch.optim.AdamW
  _partial_: true
  lr: 0.001
  betas: [0.9, 0.999]

trainer:
  _target_: myproject.Trainer
  max_epochs: 100
  callbacks:
    - _target_: myproject.callbacks.Checkpoint
      monitor: val/loss
      save_top_k: 3
    - _target_: myproject.callbacks.EarlyStopping
      patience: 10
"#;

/// `depth` targets, each the argument of the one before it.
fn nested_targets(depth: usize) -> String {
    let mut yaml = String::from("root:\n");
    for level in 1..=depth {
        let indent = "  ".repeat(level);
        writeln!(yaml, "{indent}_target_: pkg.Level{level}").unwrap();
        writeln!(yaml, "{indent}size: {level}").unwrap();
        writeln!(yaml, "{indent}name: level_{level}").unwrap();
        writeln!(yaml, "{indent}child:").unwrap();
    }
    writeln!(yaml, "{}leaf: 1", "  ".repeat(depth + 1)).unwrap();
    yaml
}

/// A target with `entries` arguments, in one flow mapping on one line.
fn long_flow_line(entries: usize) -> String {
    let mut yaml = String::from("model: {_target_: pkg.Model");
    for entry in 0..entries {
        write!(yaml, ", key_{entry}: {entry}").unwrap();
    }
    yaml.push_str("}\n");
    yaml
}

fn bench_parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse");
    let mut bench = |id: BenchmarkId, yaml: &str| {
        let parsed = parse_yaml(yaml).expect("valid YAML");
        assert!(!parsed.hydra_objects.is_empty());
        group.throughput(Throughput::Bytes(yaml.len() as u64));
        group.bench_with_input(id, yaml, |b, yaml| b.iter(|| parse_yaml(black_box(yaml))));
    };

    bench(BenchmarkId::from_parameter("typical"), TYPICAL);
    for depth in [4, 16, 64] {
        bench(
            BenchmarkId::new("nested_targets", depth),
            &nested_targets(depth),
        );
    }
    for entries in [10, 100, 1000] {
        bench(
            BenchmarkId::new("long_flow_line", entries),
            &long_flow_line(entries),
        );
    }
    group.finish();
}

criterion_group!(benches, bench_parse);
criterion_main!(benches);
