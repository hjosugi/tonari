# 画面連携ガイド

拡張表示・ミラー表示・入力共有の違いを図で確認し、送信側と受信側の組み合わせで
18 製品を絞り込めます。遅延シミュレーターでは、E14 の試験で記録した制御信号の
往復時間と tonari v0.6.0 の再送待ち時間を比較できます。
開発年表は v0.1.0 から v0.10.0 までの公開版を収録しています。

## ブラウザーで開く

[GitHub Releases](https://github.com/hjosugi/tonari/releases) の配布物から
`tonari-display-guide.html` をダウンロードして開きます。Linux 用アーカイブにも
同じファイルが入っています。tonari 本体をインストールする必要はありません。

音声は約 1 分 48 秒です。「目次と原稿」で章を選ぶと、その位置から再生します。
「出典と読み方」から MP3 を保存できます。公式資料を開くときだけインターネット接続が必要です。

## ソースから作る

このディレクトリをまとめて保存すれば、`index.html` を直接開けます。
単体 HTML を作るには、リポジトリのルートで次のコマンドを実行します。

```sh
mkdir -p target
python3 docs/display-guide/export.py > target/tonari-display-guide.html
```

Python 3 の標準ライブラリだけで、CSS、JavaScript、音声を埋め込みます。
音声には Open JTalk と HTS Voice “Mei” を使用し、間と音量を調整しました。
音声モデルは MMDAgent Project Team、© 2009–2013 Nagoya Institute of Technology,
Department of Computer Science（[CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)）。
