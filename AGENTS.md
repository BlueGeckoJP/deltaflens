# deltaflens

## 概要

画面分割機能を備えた高速な画像エクスプローラー&ビューワー。Rust + gpui で作る。Linux を最優先にする。

## 全体の構造

ウィンドウ → レイアウト（分割の木）→ 枠（Pane）→ タブ → 中身（エクスプローラーかビューワー）。

Zed の `Pane` / `PaneGroup` と同じ考え方。

## 設計の原則

- UI に依存しない部分（デコード、フォルダの走査、並べ替え、レイアウトの木など）は gpui に依存させず、UI と分ける。
- この部分にはユニットテストを書く。
- UI に依存しない部分は `deltaflens-core` に置く。gpui への依存はクレートを分けることでコンパイラーに守らせる。
- OS によって違う処理（クリップボード、XDG のパス、サムネイルのキャッシュの規格、外部コマンドの既定、隠しファイルの判定、メモリの確保の設定など）は `deltaflens-core` の `platform` に置き、ほかのコードは `platform` の項目だけを使う。今は Linux だけで、中身は `platform/linux.rs` にあり、`cfg(target_os = "linux")` で選ぶ。ほかの OS を足すときは、同じ項目を持つモジュールを横に足す。

## gpui について

- gpui は 1.0 前で API がよく変わり、AI の知識は古いことが多い。
- 推測で書かない。実装の前に `~/.cargo/registry/src/` にある `gpui` / `gpui_platform` のソースやサンプル（`examples/`）を読んで、実在する API を確かめる。

## 作業を終える前に

次をすべて通す。

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## AVIF

AVIF は Cargo の feature `avif` を有効にしたときだけ開ける。デコードには dav1d を使うので、ビルドする環境に dav1d の開発用のパッケージを入れる（pkg-config で見つかる必要がある）。

- Debian / Ubuntu: `libdav1d-dev`
- Arch: `dav1d`

```sh
cargo run --features avif
cargo test --workspace --features avif
```

既定の feature では、システムのライブラリなしでビルドでき、AVIF は対応形式に入らない（エクスプローラーにも ←→ の一覧にも出ない）。

## HEIF

HEIF（`.heif` / `.heic` / `.hif`）は Cargo の feature `heif` を有効にしたときだけ開ける。デコードには libheif（`libde265` プラグインを含む）を使うので、ビルドする環境に libheif の開発用のパッケージを入れる（pkg-config で見つかる必要がある）。

- Debian / Ubuntu: `libheif-dev`、`libheif-plugin-libde265`
- Arch: `libheif`

```sh
cargo run --features heif
cargo test --workspace --features heif
```

既定の feature では、libheif なしでビルドでき、HEIF は対応形式に入らない。

## Video

動画は Cargo の feature `video` を有効にしたときだけ開ける。再生には GStreamer（1.24 以上、`videoconvertscale` 要素および DMA-DRM ネゴシエーションを含む）を使うので、ビルドする環境に GStreamer の開発用のパッケージを入れる（pkg-config で見つかる必要がある）。動かす環境とテストする環境には、`playbin3` などの要素と、コンテナーやコーデックのプラグインも入れる。

- Debian / Ubuntu: `libgstreamer1.0-dev`、`libgstreamer-plugins-base1.0-dev`。プラグインは `gstreamer1.0-plugins-base`、`gstreamer1.0-plugins-good`、`gstreamer1.0-libav`
- Arch: `gstreamer`、`gst-plugins-base`。プラグインは `gst-plugins-good`、`gst-libav`

```sh
cargo run --features video
cargo test --workspace --features video
```

既定の feature では、GStreamer なしでビルドでき、動画は対応形式に入らない。

## コードの約束

- パスは `String` ではなく `PathBuf` / `&Path` で持つ。
- 拡張子の判定は大文字と小文字を区別しない。
- テスト以外では `unwrap` / `expect` を使わず、エラーは `eyre::Result` で返す。
- 自前で書く前に、標準ライブラリや既存の依存に同じ機能がないか確かめる。
- データの持ち方は、使い方（どう探すか、どう更新するか）に合わせる。
- YAGNI。今の Issue に要らない抽象化や拡張はしない。

## 依存の追加

Issue に書かれていない依存を追加するときは、PR の説明に理由を書く。

## 言語

コードのコメントとコミットメッセージは英語で書く。
