---
name: tonari-check
description: tonari の Rust、GTK、Mutter、映像転送や配布の変更を検証し、単体試験、隔離したデスクトップ、実機測定を区別して報告するときに使う。
---

# tonari の変更を検証する

変更内容に合う試験を選ぶ。Cargo の出力先は `CARGO_TARGET_DIR` が優先される。同時に別のビルドがある場合は試験する本体と input-logger を専用ディレクトリへコピーしてから使う。

## ローカル

```sh
# OpenSSL 3 が別パッケージになっている Arch 系で必要な場合だけ指定
if [ -f /usr/lib/openssl-3/libssl.so ] && [ -d /usr/include/openssl-3/openssl ]; then
    export OPENSSL_LIB_DIR=/usr/lib/openssl-3 OPENSSL_INCLUDE_DIR=/usr/include/openssl-3
fi
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked --bins --examples
```

配布に触れたら `shellcheck install.sh update.sh uninstall.sh pair.sh scripts/*.sh`、`actionlint`、`scripts/test-install.sh "${CARGO_TARGET_DIR:-target}/release/tonari"` を実行する。最後の試験は一時 HOME で取得先と更新・削除を検証する。ARM64 上でのネイティブ実行は別途確認する。

## 映像と入力

VA-API と Mutter がある端末では、実デスクトップへテスト入力を送らず、独立した D-Bus と Wayland の次の試験を使う。

- 拡張画面、再接続、ログ、入力には `scripts/e2e.sh`。ミラーと縮小時の座標には `TONARI_E2E_MIRROR=1 scripts/e2e.sh`。
- 接続中のスリープ抑止には `TONARI_E2E_SLEEP=1 scripts/e2e.sh`。一時的にホストの logind を使う。値を `0` にすると無効設定、`fail` で取得失敗を検証できる。
- GTK の設定、画面端、クリップボードには `scripts/desktop-e2e.py`。
- スクリプトが表示する一時ディレクトリには試験用の鍵や画面がある。必要な数値だけ取り出し、今回の試験用ディレクトリだけを片付ける。

`probe --latency` の時計はサーバー上の `examples/input-logger --clock` が描画する。描画から復号までの時間、制御 RTT、キーフレーム要求、未復旧パケットを別々に集計する。静止画の低 fps から欠落数を推定しない。2 台の試験では時計のずれと経路を記す。
