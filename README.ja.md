# tonari

[English](README.md)

tonari は、ある Linux PC の画面・キーボード・マウスを、隣の GNOME 機に貸し出すツールです。GNOME 機から見ると、ワイヤレスディスプレイを 1 枚つないだのと同じようにモニターが増え、貸した側の PC のキーボードとマウスでそのまま操作できます。接続先の画面を選んでミラーすることもできます。

[画面連携ガイド](https://github.com/hjosugi/tonari/tree/main/docs/display-guide)では、
18 製品を比較し、往復時間を変えて映像の再送が間に合うか試せます。
[リリースの配布物](https://github.com/hjosugi/tonari/releases)から
`tonari-display-guide.html` を保存してブラウザーで開くと、音声解説もオフラインで利用できます。

```
 GNOME 機 (サーバー)                             隣の PC (クライアント)
 ┌──────────────────────────────┐               ┌──────────────────────────────┐
 │ mutter: 仮想モニター         │  H.264 / RTP  │ 全画面ウィンドウ、VA-API で  │
 │   → PipeWire → VA-API 符号化 │ ────────────► │ 復号、DMA-BUF のまま         │
 │                              │ AES-GCM/UDP   │ 合成器へ                     │
 │ mutter の remote desktop API │ ◄──────────── │ キー、クリック、スクロール、 │
 │   ← キー、ボタン、ポインタ   │ TLS 1.3/JSON  │ ポインタ位置                 │
 └──────────────────────────────┘               └──────────────────────────────┘
```

## 同じ画面を映す

両端を 0.2.1 以降に更新し、端末を相互登録します。接続される側の `~/.config/tonari/config` の既存の `[server]` に `allow_mirror = true` を追加し、`systemctl --user restart tonari.service` を実行します。この設定では登録済みの全クライアントがプライマリ画面の内容を見て操作できます。

接続元で次のように実行します。

```sh
tonari connect e14 --mirror --windowed
tonari connect e14 --mirror --size 1280x720   # 転送する映像を縮小
```

接続中の切り替えは **Ctrl+Alt+Shift+M** です。切り替えるたびに再接続します。拡張からミラーに移ると仮想モニターが消えるため、そこにあるウィンドウは別の画面へ移ります。ミラーでは本体の解像度とリフレッシュレートを保ち、映像だけを縦横比を維持して指定サイズ内に収めます。画面構成を変えた後は再接続してください。静止画面では送信頻度が下がります。

### 1 番と 5 番だけをミラーする

両端に 0.8.0 以降が必要です。配信側で `allow_mirror = true` に加えて
`[server]` に `allow_displays = true` を設定し、サービスを再起動します。
登録済みの全端末にメイン以外の画面の共有と操作を許可します。
手元での選択は、この許可の範囲を制限するものではありません。

歯車 →「画面」で「ミラーのみ」をオンにし、一覧の 1 番と 5 番にチェックします。
各画面の表示先を選んで「保存して適用」を押します。オフにすると、選んだミラーと
拡張画面を同時に使えます。ミラーの選択が空で「ミラーのみ」がオンの場合は
メイン画面を映します。

```sh
tonari displays e14
tonari connect e14 --mirror-monitors 1,5 --windowed
tonari connect e14 --mirror-monitors 1@0,5@1
tonari connect e14 --extend --monitor 0 --mirror-monitors 5@1
tonari connect e14 --extend --relative-to 3 --position top --edge auto
```

- 接続先は `tonari displays` の **1 始まり**の番号か端子名で指定します。左から順に、同じ横位置なら上から並べます。GNOME の番号とは異なる場合があります。設定画面では端子名を保存します。端子が使えない場合、その画面を別の画面に置き換えません。
- `@` の後は手元の `--monitor` と同じ **0 始まり**の番号です。指定を省くと最初の映像は既定の画面、追加分はウィンドウになります。`--windowed` ならすべてウィンドウです。拡張を併用するときは拡張が最初の映像です。
- 画面ごとに 1 接続を使います。サーバーの `max_clients`（既定 4）を確認してください。最初のウィンドウを閉じるとまとめて終了します。閲覧専用は全ウィンドウに適用します。画面端の移動を管理するのは最初のウィンドウです。

## 手元にあるように感じる仕組み

- **拡張表示ではモニターが 1 枚増えます。** クライアントがつなぐと、mutter がクライアントの解像度とリフレッシュレートどおりの仮想モニターを追加し、切るとなくなります。挨拶なしに切れた場合は 20 秒待つので、Wi-Fi が一瞬途切れてもウィンドウの配置は崩れません。
- **カーソルの形も共有します。** 0.3.0 以降の接続先では、文字入力やサイズ変更のカーソルも映像に含めます。通信の遅れが気になる場合は、設定で手元のカーソルも表示できます。旧サーバーでは手元のカーソルを使います。
- **映像をクリックするとキーを転送します。** 物理キーコードで送るので、接続先のキー配列と入力メソッドがそのまま効きます。映像からポインターを外すか別のウィンドウに移ると、キーとショートカットは手元に戻ります。Alt を押したまま映像をクリックし直すと、次のキーにも Alt が効きます。
- **経路が短い。** GPU からの取り込み (DMA-BUF) → B フレームなし・参照 1 枚・小さなバッファで VA-API 符号化 → UDP の RTP → VA-API 復号 → DMA-BUF のまま GTK と合成器へ。通常のパケットは待たずに処理し、欠落時だけ並べ替えと部分再送を試します。

## 測った遅延

表は 0.1 系の測定値です。同じ端末で暗号化を有効にした 720p の試験では、299 フレームで中央値 24 ms、95 パーセンタイル 26 ms でした。

リモートのモニター上でアプリが 1 フレーム描いてから、そのフレームがクライアントで復号されるまでの時間です。`scripts/e2e.sh` で測りました。テスト用アプリが各フレームに時刻を描き、probe が復号した映像からそれを読み取ります。両端とも ThinkPad X13 Gen 1 (Ryzen 5 PRO 4650U、Radeon Vega、mutter 51.1、GStreamer 1.28.9) の 1 台で動かし、H.264 20 Mbit/s です。

| 解像度 | 中央値 | 95 パーセンタイル |
|---|---|---|
| 1280×720 @ 60 | 25 ms | 26 ms |
| 1920×1080 @ 60 | 36 ms | 38 ms |

このうち約 16 ms は、リモート側の合成器の 1 フレーム (アプリの描画 → mutter の合成 → 取り込み) です。符号化は 720p で約 6 ms です。実際のネットワークでは、これに片道の通信遅延と、クライアント側で最大 1 リフレッシュ分の表示待ちが加わります。Wi-Fi では通信が支配的で、混んだ 5 GHz なら 3〜30 ms 程度に、ときどき跳ねが加わります。いちばん効く改善は有線化です (USB の有線 LAN アダプタでも十分です)。

### 2 台で拡張画面の遅延を測る

ペアリング済みの 2 台に同じ版の Linux 配布物（0.7.0 以降）を展開し、それぞれの展開先で実行します。配信側には Mutter と VA-API エンコーダーが必要です。TCP・UDP 7391 番に接続できる経路を使います。

```sh
# 配信側で専用のデスクトップを起動
./scripts/measure-server.sh "$(tailscale ip -4)" 7391 ./tonari

# 2 分以内に受信側で実行。e14 を登録済みの Tailscale 名に置き換える
./tonari probe e14 --port 7391 --size 1280x720 --refresh 90 --seconds 60 --latency
```

配信側は既存のペアリングを使い、隔離した Mutter の仮想画面に時計と描画番号を描いて、測定が終わると終了します。受信側は制御通信の往復時間が最短だったときの中点から、2 台の単調時計のずれを推定します。往路と復路の差による誤差はその往復時間の半分以内で、ほかに時計の進み方の違いとミリ秒への丸めが影響します。旧版の配信側との疎通確認には `--latency` を外します。

描画から復号までの中央値・p95、制御通信の往復時間、1 分間のキーフレーム要求、未復旧パケットを分けて確認します。`clock frames` の欠番には、取り込みの省略やバーコードの読み取り失敗も含みます。同じ描画の再送は 1 回だけ数えます。液晶に表示されるまでの時間は含みません。

## 必要なもの

| | サーバー (モニターが増える側) | クライアント (画面を貸す側) |
|---|---|---|
| デスクトップ | Wayland の GNOME (mutter)。51 で確認。新しい mutter の固定モード付き仮想モニターを使うため GNOME 50 以降 | Linux のデスクトップなら何でも (Wayland / X11) |
| ライブラリ | GStreamer 1.24 以降、PipeWire と VA のプラグイン、good と bad | GTK 4.14 以降、GStreamer 1.24 以降、gtk4 シンク、good と bad、VA |
| GPU | VA-API の H.264 (または HEVC) エンコーダ: AMD (Mesa)、Intel | VA-API のデコーダ。なければ gst-libav で CPU 復号 |
| ネットワーク | クライアントから届くこと。Tailscale は最初から許可 | |

`tonari doctor` がこれらを確認し、足りないパッケージ名を表示します。

## インストール・アップデート・アンインストール

対象は Linux です。インストーラーは `uname -m` に従い x86_64 または aarch64 の
配布物を選びます。[リリース](https://github.com/hjosugi/tonari/releases)に対応する
アーカイブがない場合はソースからビルドしてください。ARM でもサーバー側には
VA-API 対応のエンコーダーが必要です。

### インストール

```sh
# GNOME 機 (モニターが増える側、サーバー)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- server

# 画面を貸す PC (クライアント)
curl -fsSL https://raw.githubusercontent.com/hjosugi/tonari/main/install.sh | sh -s -- client
```

`~/.local/bin/tonari` に入ります。`server` は systemd ユーザーサービスを、`client` はアプリ一覧に項目を足します。

Arch Linux では PKGBUILD で指定した公開版から [tonari-bin をビルド](packaging/aur/tonari-bin/)
できます。パッケージで導入した場合は更新と削除に pacman を使います。

ソースから入れる場合 (Rust 1.92+、OpenSSL 3 以降・GTK 4・GStreamer 開発ファイル必要):

```sh
cargo install --git https://github.com/hjosugi/tonari
tonari setup server   # または tonari setup client
```

### アップデート

```sh
tonari update
```

役割の指定は不要です。配布ファイルの SHA-256 を照合し、鍵と設定を残して本体を入れ替えます。
稼働中のサーバーは再起動し、接続が一度切れます。クライアントは開き直してください。
0.1 系からの初回更新は、リポジトリで `./update.sh` を実行するか、上のインストールコマンドを再実行します。

### アンインストール

クライアントを終了してから実行します。

```sh
tonari uninstall
```

**既定でペアリング鍵、設定、端末 ID とローカルの監査ファイルも削除します。**
再インストール時に使うデータを残す場合だけ `tonari uninstall --keep-data` を使います。
OS のパッケージ、journald の記録、その他のファイルは残ります。相手機の登録は相手機で削除してください。

リポジトリからは `./install.sh server` または `./install.sh client`、
`./update.sh`、`./uninstall.sh` も使えます。保存先を変えた場合は同じ
`TONARI_BIN_DIR` と XDG の設定を使ってください。

### 初回のペアリングと 0.1 からの移行

両端を更新してクライアントを起動し直します。旧版とは接続できません。
両端で `tonari identity` を実行し、表示された公開鍵の SHA-256 指紋を
相手の画面か検証済みの経路で確認します。秘密鍵を含む
`~/.config/tonari/identity.pem` は端末間でコピーしないでください。

リポジトリまたは展開した配布物で次のコマンドを実行します。各変数には
確認済みの相手の指紋を指定します。サーバーのユーザーサービスは登録時に再起動します。

```sh
./pair.sh server "$CLIENT_FINGERPRINT"       # サーバーで実行
./pair.sh client e14 "$SERVER_FINGERPRINT"  # クライアントで実行
tonari probe e14                            # 映像を確認
```

手動で登録する場合は、それぞれの `~/.config/tonari/config` に下の設定を加えます。
山括弧の部分は相手の指紋 64 桁に置き換えます。

```ini
# サーバー側。複数のクライアントはカンマで区切る
[server]
clients = <クライアントの指紋>
```

```ini
# クライアント側。接続コマンドで指定する名前ごとに登録
[peers]
e14 = <サーバーの指紋>
```

サーバーで `systemctl --user restart tonari.service` を実行し、
クライアントで `tonari probe e14` を試します。接続を取り消すには
該当の指紋を削除してサービスを再起動します。

## 使い方

```sh
tonari connect my-desktop          # ホスト名、IP アドレス、Tailscale の名前
```

既定の接続先を決めておけば、アプリ一覧やショートカットから起動できます。

```ini
# ~/.config/tonari/config
[client]
host = my-desktop
```

例: 隣の機械 E14 を既定にする (hjosugi/dotfiles の knowledge メモ 2026-12-14-tonari-virtual-monitor.md 参照):

```ini
# ~/.config/tonari/config
[client]
host = e14
```

```sh
tonari probe e14 --seconds 5   # ウィンドウなしの疎通・fps・RTT 確認
tonari connect                 # 全画面で繋ぐ (Ctrl+Alt+Shift+D で手元に戻る)
```

`tonari probe` はウィンドウを開かずにフレームレートと往復時間を出すので、まずこれで確認します。

ウィンドウは 1 枚目のモニターに全画面で開き、新しくできたリモートのモニターを映します。配置はサーバー側の「ディスプレイ」設定で、ほかのモニターと同じように変えられます。

| キー (クライアント) | 動作 |
|---|---|
| Ctrl+Alt+Shift+D | この PC に戻る (最小化。映像は止め、モニターは残す) |
| Ctrl+Alt+Shift+Q | 切断して終了する |
| Ctrl+Alt+Shift+, | 設定を開く |
| Ctrl+Alt+Shift+M | 拡張とミラーを切り替える |
| Ctrl+Alt+Shift+X | 全画面の切り替え |
| Ctrl+Alt+Shift+S | 映像と通信の統計を表示・非表示 |
| Ctrl+Alt+Shift+Z | 閲覧専用の切り替え |
| Super+Esc | GNOME の機能: システムショートカットを手元のデスクトップに戻す |

映像をクリックしたとき、GNOME がショートカットの転送許可を求めることがあります。Super や Alt+Tab も送るなら許可してください。送らない場合は `--no-grab` で起動します。`tonari toggle` (または表示設定を付けずに `tonari connect` をもう一度実行) で、動いているウィンドウを出したり隠したりできるので、グローバルショートカットに割り当てると便利です。

### 画面端から隣の PC を操作する

両端を 0.4.0 以降に更新し、接続先で `[server] allow_mirror = true` を設定します。登録済みの全端末に本体の操作とミラーを許可するため、登録先を確認してください。手元の歯車 →「入力と共有」で「画面端から接続先の本体へ移動」をオンにし、位置を保存します。手元の GNOME で入力共有の許可が必要です。

- 拡張では `tonari connect e14 --extend --edge auto` で接続先の「ディスプレイ」設定を使えます。仮想画面と共有可能な各画面が辺で接する範囲を使います。上下左右に複数の隣接画面がある配置や、1 辺の途中で移動先が変わる配置に対応します。手元では各画面の外周だけで切り替え、隣の手元画面との境目はそのまま通れます。
- ミラーや自動判定できない構成では `tonari connect e14 --mirror --edge left` のように、手元から見た相手の位置を指定します。上下左右を判定できない場合は、位置を選ぶまで切り替えません。
- 指定した端を越える方向に動かすと、最小化中でも相手の本体にマウスとキーが移ります。最小化中は映像を止めたまま操作できます。手元の方向に戻すか **Ctrl+Alt+Shift+D** または **Super+Esc** で解除します。`--no-edge` でその回の切り替えを無効にできます。
- tonari のウィンドウで Alt を押してから画面端を越えると、そのまま接続先のショートカットを使えます。最小化中やほかのアプリから移る場合は、端を越えてから Alt を押してください。
- ミラーを全画面で表示している間は端で切り替えず、ポインターはウィンドウの中に留まります。映像が手元の画面全体を覆っているためです。ウィンドウ表示か最小化に戻すと切り替えが再開します。拡張では全画面でも切り替えます。
- 0.4.1 以降は、GNOME のホットコーナーやウィンドウのボタンを使えるよう、端の両隅を各 48 論理ピクセル（短い辺では辺の長さの 1/4 まで）手元に残します。「入力と共有」で「画面の隅では切り替えない」をオフにすると端全体を使えます。

### 映像だけを見る

`tonari connect e14 --mirror --view-only` で閲覧専用にできます。接続中は tonari のウィンドウで **Ctrl+Alt+Shift+Z** を押すと、映像を止めずに切り替えられます。接続先の本体を画面端から操作中なら、先に **Ctrl+Alt+Shift+D** で手元に戻ります。

- 閲覧専用の間は、手元からのキー、マウス、画面端の移動と双方向のクリップボード共有を停止します。解除後にキーを送るには映像をクリックします。
- 自動再接続でも維持します。次回の起動にも使うには「入力と共有」の「閲覧専用」を保存してください。この設定は手元での誤操作防止用です。接続先で登録済み端末の権限を制限する機能ではありません。

### 設定とクリップボード共有

ウィンドウ左上の歯車を押します。全画面では画面上端の中央にポインタを移すとボタンが出ます。Esc で変更を破棄できます。

- ウィンドウの端をドラッグすると映像が縦横比を保って収まります。設定で解像度やミラー共有を変えると再接続します。拡張では仮想画面の大きさが変わり、ウィンドウが他の画面に移る場合があります。ミラーでは映像の上限だけを変えます。
- 「切断」はウィンドウを残し、「終了」は閉じます。通信が切れたときは既定で自動再接続します。「切断」後は「再接続」を押すまで待機します。
- 「保存して適用」で接続先とポートごとに `~/.local/state/tonari/view-*.ini` に保存します。起動時はコマンドライン、保存した設定、`[client]` の順に優先します。`--extend` で拡張を指定できます。

両端を 0.3.0 以降に更新し、接続先の `[server]` に `clipboard = true` を追加して `systemctl --user restart tonari.service` を実行します。接続元の「クリップボードを共有」もオンにします。両端の `--clipboard` でも有効にできます。

- 接続元からは Ctrl+V、Ctrl+Shift+V、Shift+Insert で送ります。接続先で新しくコピーした内容は接続元のクリップボードを置き換えます。接続時に既存の内容は送信しません。
- テキストと PNG を 1 件 1 MiB まで、フォーカスのある接続で共有します。TLS 制御接続を使い、内容はログに残しません。ファイル転送には対応していません。
- 共有中は接続先の別のアプリがコピーした情報も届きます。機密情報を扱う場合は共有をオフにしてください。`--no-clipboard` でも無効にできます。

### 拡張画面でポインターが遅いとき

まず手元のマウスだけで、描画負荷を下げて試します。映像をクリックし、閲覧専用がオフになっていることを確認してください。

```sh
tonari connect e14 --extend --size 1280x720 --refresh 60 --cursor local --no-edge --stats
```

- `--cursor local` は手元で即座にポインターを描きます。接続先のマウスも使う場合は `both`、接続先の形状だけを表示する場合は `remote` を選びます。旧サーバーでは `local` でも両方が見える場合があります。
- 歯車から手元のモニター、追加画面の位置、解像度、Hz（空欄で自動）、カーソル、転送量を選べます。同じ接続先に再度 `connect` すると、開いているウィンドウに指定した表示設定を反映します。画面モードや映像へのカーソル合成が変わると再接続します。例として `tonari connect e14 --size 1920x1080 --refresh 59.94 --max-bitrate 8000` で解像度、Hz、上限を変更できます。
- `--position right` は本体の右側に追加画面を置きます。接続先で `[server] allow_position = true` または `serve --allow-position` が必要です。登録済み端末に一時的な配置変更を許可します。基準はメイン画面です。`--relative-to DP-1` などで変えられます。既存画面同士の位置関係を保ち、指定場所が埋まっている場合や複製中は GNOME の配置を維持します。
- この配置で本体のマウスを追加画面へ動かすには、本体画面の右端を越えます。手元のマウスで本体まで操作する場合は、上記の「画面端」の許可を確認し、`--no-edge` を `--edge auto` または `--edge left` に変えます。

### 映像と通信

両端を 0.4.1 以上に更新し、歯車 →「映像と通信」で設定します。通信設定だけを変える場合は「保存して適用」で接続を維持します。旧サーバーでも通常の接続と短時間の並べ替えは使えます。

- **Ctrl+Alt+Shift+S** で、フレームレート、受信ビットレート、最新の制御通信の往復時間（RTT）と直近最大 30 回のピークを表示します。「復旧」は並べ替え、前方誤り訂正（FEC）、再送で間に合った映像パケット、「欠落」は間に合わなかったパケットの接続後の累計です。画面が静止しているときも fps は下がります。
- 転送量が多い場合は上限を 5 または 8 Mbit/s にします。接続先の上限を超える指定は切り詰めます。自動調整を有効にすると、往復の遅れや映像の復旧要求が続いたときに下げ、安定後に段階的に戻します。エンコーダーが動作中の変更に対応している場合に使えます。
- 再送を有効にすると、連番が抜けた場合に限り、最大 16 個の再送を TLS 経由で要求します。送信側はその接続の直近 128 個の暗号化済みパケットを保持し、150 ms 以内のものを一度だけ再送できます。受信側は最大 16 ms を目安に待ち、補えなければキーフレームを要求します。古いパケットは後から表示しません。
- ポインターの移動が連続するときは送信前に最新の座標にまとめます。クリックやキー入力は直前の座標を送ってからすぐに転送します。

### オプションと設定ファイル

コマンドラインの指定は、`~/.config/tonari/config` の `[client]` か `[server]` にも書けます。

| キー | 既定値 | |
|---|---|---|
| `[client] host` | | 接続先 |
| `[client] monitor` | 0 | 使う手元のモニター |
| `[client] size`, `refresh` | 手元のモニターの値 | リモートのモニターのモード。例: `2560x1440` |
| `[client] windowed`, `grab_shortcuts`, `stats` | false, true, false | |
| `[client] reconnect` | true | `--no-reconnect` で自動再接続を無効化 |
| `[client] cursor` | remote | remote, local, both。`--local-cursor` と旧設定 `local_cursor = true` は both 相当 |
| `[client] mirror_monitors` | 空欄 | ミラーする画面と表示先（例 `DP-1@0,HDMI-1@1`） |
| `[client] relative_to` | primary | 拡張の基準画面 |
| `[client] position` | auto | 本体から見た追加画面の位置。auto, left, right, top, bottom |
| `[client] clipboard`, `[server] clipboard` | false, false | 両端で許可した場合のみ共有 |
| `[client] view_only` | false | 閲覧専用で開始 |
| `[client] protect_corners` | true | 画面の両隅を切り替え対象から除外 |
| `[client] edge_switch`, `edge_position` | false, auto | 画面端で切り替える。位置は auto, left, right, top, bottom |
| `[client] mirror` | false | 接続元からミラーを要求する |
| `[server] allow_mirror` | false | 登録済みクライアントにミラー要求を許可する |
| `[server] allow_displays` | false | 共有や配置の対象をメイン以外にも広げる |
| `[server] allow_position` | false | 登録済みクライアントに追加画面の配置を許可する |
| `[server] mirror` | false | すべての接続で本体のプライマリ画面を共有する |
| `[server] listen`, `port` | 0.0.0.0, 7290 | 制御は TCP、映像は UDP、同じ番号 |
| `[server] allow` | | 追加で許可するネットワーク。例: `192.168.1.0/24` |
| `[server] bitrate` | 20000 | 映像ビットレートの上限（kbit/s） |
| `[server] target_usage` | Radeon H.264 は 2、他は 6 | VA エンコーダーのプリセット（1〜7） |
| `[server] rate_control` | auto | auto, cbr, vbr。自動調整中の対応 Radeon H.264 では可変、それ以外は固定 |
| `[server] adaptive_bitrate` | true | false または `serve --fixed-bitrate` で固定し、接続元からの上限変更も無効化 |
| `[client] max_bitrate` | 0 | 接続先ごとの上限（kbit/s）。0 で接続先の値を使用 |
| `[client] adaptive_bitrate`, `repair` | true, true | ビットレートの自動調整、欠落パケットの再送 |
| `[server] fec` | false | 対応するクライアントへ復旧用パケットを追加送信 |
| `[server] codec` | h264 | または h265 |
| `[server] grace` | 20 | クライアントの戻りを待つ秒数 |
| `[server] max_clients` | 4 | 同時に接続できる画面数 |
| `[server] keep_awake` | true | 接続中は logind のスリープ抑止を保持する |

### スリープ復帰後のロック画面

接続先が復帰してネットワークにつながると、既定では自動で再接続します。
ログイン済みの GNOME でロック画面の共有が許可されていれば、
`tonari connect e14 --mirror` で映像をクリックし、通常どおりパスワードを入力します。
ロック画面の表示中はサーバーがクリップボード共有を停止します。
解除後に本体の前にいる人も操作できる点に注意してください。

GNOME は通常、ロック中の画面共有を停止します。`Session creation inhibited` と表示されたら、
接続先でロックを解除してください。ロック中も共有する場合は、
[Allow Locked Remote Desktop](https://extensions.gnome.org/extension/4338/allow-locked-remote-desktop/)
などの設定が tonari 以外の画面共有にも及ぶことを確認してください。
tonari はスリープ中の PC の起動や、OS 起動直後の初回ログインには対応していません。

### 接続中のスリープ抑止

認証後に映像の準備ができると、接続先で systemd-logind にスリープの抑止を要求します。
無操作や映像の一時停止中も保持し、切断時に接続ごとに解除します。再接続待ちの
仮想画面だけが残っている間は保持しません。画面ロックや蓋を閉じたときの動作は変えません。
自動サスペンドを有効のままにするには
`[server]` に `keep_awake = false` を書くか、`tonari serve --allow-sleep` で
起動します。

接続先で現在の抑止と取得・失敗・解除の履歴を確認できます。取得に失敗しても接続は続き、
OS の設定に従ってスリープします。強制終了時は OS が抑止を解除し、解除ログが残らないことがあります。

```sh
systemd-inhibit --list --no-pager | grep -F tonari
journalctl --user -u tonari.service --since today -o json-pretty \
  TONARI_EVENT=sleep_inhibited TONARI_EVENT=sleep_inhibit_failed TONARI_EVENT=sleep_released
```

切断後も動かしたい処理は、接続先でその処理自体に抑止を付けます。例えば
`systemd-inhibit --what=sleep --why="Build" cargo build --release` はビルドの終了まで抑止を維持します。

### Wi-Fi での前方誤り訂正（FEC）

FEC 対応版で、接続先の `[server]` に `fec = true` を書いてサービスを再起動するか、
`tonari serve --fec` で起動します。`tonari probe HOST` の `video FEC: on` で
有効になったことを確認できます。片方が旧版なら従来の方式でつながります。

同一フレーム内の映像パケット 2〜16 個に対し、暗号化した復旧用パケットを 1 個追加します。
16 個ならパケット数は 6.25% 増え、短い組では比率が上がります。1 個だけなら追加しません。
組の中で 1 個欠けても復旧用パケットが間に合えば、再送を待たずに復元できます。
復元できない場合は従来の再送やキーフレーム要求を使います。帯域に余裕がない場合は既定のオフで使います。

`tonari probe HOST --drop-every 100` で受信する UDP データグラムを 100 個に 1 個捨てられます。
復旧用パケットや再送も対象なので、模擬欠落数と映像の欠落数が異なる場合があります。

## セキュリティ

登録した端末には GNOME セッション全体を操作する権限があります。接続元は既定で Tailscale のアドレス範囲に限定します。LAN では `--allow` または `[server] allow` で接続元を絞り、ファイアウォールではその相手に限って TCP・UDP 7290 を許可します。

どの経路でも制御・入力には公開鍵を相互確認する TLS 1.3 を使います。
接続ごとに TLS exporter とクライアント ID から方向別の鍵を導出します。
両端の OpenSSL が 3.5 以上なら、鍵交換は P-256 と ML-KEM-768 の組み合わせになり、いま記録された通信を将来の量子計算機で解読されにくくします。それ以外は P-256 だけです。使われた鍵交換は `tonari probe`、統計表示、サーバーのログに出ます。この端末で使えるかは `tonari doctor` で確認できます。端末の身元の署名は ECDSA P-256 のままです。
符号化後の RTP 全体と UDP 疎通確認を AES-256-GCM で認証・暗号化し、重複パケットを破棄します。通信量、タイミング、接続元・宛先は隠れません。
端末の侵害や管理者による記録には対応しません。官公庁などでの利用には別途審査が必要です。

### 監査ログ

サーバーは認証後の接続・切断、モニターの作成・削除、スリープ抑止の取得と解放を
journald に送ります。
`journalctl --user -u tonari.service -o json-pretty TONARI_EVENT=disconnect`
で時刻、セッション ID、端末 ID、公開鍵の指紋、接続元、画面サイズ・Hz、
入力イベントの合計を確認できます。数えるのは連続した移動をまとめた後に
Mutter に送ったイベントです。キー内容や座標は記録しません。

`[server]` に `audit = file` を加えると
`~/.local/state/tonari/audit.jsonl` にも追記します。10 MiB ごとに
直前の 1 世代を `.1` に保存します。ファイルは所有者専用です。
監査データには接続元などが含まれ、端末の利用者が変更できるため、
証跡の保全が必要な場合は別途管理された収集先に転送してください。

### FIPS モード

両端で `tonari doctor --fips` を実行します。OpenSSL 3.x の FIPS provider
と既定の `fips=yes` が有効で、必要な暗号が利用可能かを調べます。
初回の鍵生成前から有効にし、クライアントとサービスの両方に同じポリシーを適用します。
`--fips` または以下の設定で必須にすると、条件を満たさない場合は起動を拒否します。
OS の FIPS フラグや OpenSSL の FIPS 既定値が有効な場合も自動で必須になります。

```ini
[security]
fips = true
```

このモードでは TLS 1.3 の鍵交換は P-256、署名は ECDSA、暗号は AES-256-GCM で、ML-KEM との組み合わせは使いません。
UDP 送信では FIPS provider の内部で IV を生成します。
ML-KEM 必須の環境には対応していません。相手の設定は遠隔検証できません。

**tonari は FIPS 140-2/3 の認証を取得していません。** 検証対象は
指定の環境・設定で使う暗号モジュールです。実際のモジュールの版、証明書、
運用条件を [OpenSSL の手引き](https://docs.openssl.org/3.0/man7/fips_module/)
と [CMVP](https://csrc.nist.gov/projects/cryptographic-module-validation-program/validated-modules/search)
で確認してください。配布物はシステムの OpenSSL 3 を利用します。
Tailscale、GTK、GStreamer、VA-API はこの確認の対象外です。

## 困ったとき

- 両方の機械で `tonari doctor` を実行する。
- `tonari probe HOST` はウィンドウなしで接続し、フレームレート、ビットレート、往復時間の中央値・p95・最大値、復旧したパケット数と未回復の数を表示します。`--snapshot frame.png` でモニターに映っているものを保存します。
- サーバーのログ: `journalctl --user -u tonari -f`。詳しく見るなら `tonari -vv serve`。
- Wi-Fi でときどき映像が止まる場合は「映像と通信」で自動調整と再送を確認し、上限を下げる、5 GHz か有線にする、クライアントの `net.core.rmem_max` を 2 MiB 以上にする (doctor が確認します)。

## 開発

```sh
cargo test
cargo test --release packet_cost -- --ignored --nocapture
cargo build --release --bins --examples
scripts/desktop-e2e.py  # GTK の入力・共有・再接続と 5 画面から 2 画面の選択
TONARI_EDGE_E2E=1 scripts/desktop-e2e.py  # GNOME 51 の隔離環境で両端の配置変更と画面端を確認
TONARI_E2E_SLEEP=1 scripts/e2e.sh
TONARI_E2E_FEC=1 TONARI_E2E_DROP_EVERY=100 scripts/e2e.sh
TONARI_E2E_MIRROR=1 scripts/e2e.sh  # ミラー・入力座標・表示切り替え
scripts/e2e.sh     # 入れ子の headless mutter で、モニター・映像・入力・遅延を確認
```

`scripts/e2e.sh` は専用の D-Bus セッションで別の headless mutter を動かすので、使っているデスクトップには触りません。VA-API の使える GPU が必要です。

## ライセンス

MIT
