// Each entry describes the configurations compared here. Host and receiver are directional.
const labels = ['拡張表示', 'ミラー表示', '入力共有'];
const narration = {
  "chapters": [
    {
      "title": "画面をつなぐ三つの方法",
      "start": 0,
      "text": "隣にあるノートパソコン。今の作業に、どう使いますか。左で文章を書きながら、右に資料を置きたい。そんなときは、画面の拡張です。目の前の画面を、そのまま相手にも見せたいなら、ミラー表示です。両方のパソコンで、それぞれのアプリを動かしたい。そんなときは、マウスとキーボードだけを共有します。"
    },
    {
      "title": "製品選びのポイント",
      "start": 24.73,
      "text": "製品を選ぶときは、画面を送る側と、受け取る側を、分けて考えましょう。例えば、Macの画面を、iPadに広げるなら、Sidecarが使えます。Linux同士なら、tonariと、Mirror Hallが候補です。入力だけを共有するなら、Deskflowも選べます。"
    },
    {
      "title": "平均とピークの違い",
      "start": 45.93,
      "text": "ここで、E14を使った、ミラー表示の記録を見てみましょう。一分間に受信した映像は、3,221フレーム。平均すると、毎秒およそ54 フレームです。一方、制御信号の往復時間の中央値は、7.5 ミリ秒。最も長いときは、およそ1.9 秒に達しました。この1.9 秒は、画面の表示にかかった時間とは違います。再送の要求は、0 回でした。"
    },
    {
      "title": "映像の欠けを直すには",
      "start": 77.29,
      "text": "映像の一部が欠けたとき、送り直してもらうには、通信の往復を待つ必要があります。そこで、tonariでは、映像と一緒に、復元用のデータを送る方法も選べます。ひと組の中で、欠けた映像パケットがひとつなら、手元で復元できます。そのぶん、通信量は増えます。次の試験では、同じ映像を使って、復元機能の有無で、映像の止まる時間がどう変わるかを比べましょう。"
    }
  ],
  "bars": [28, 26, 25, 26, 28, 27, 25, 26, 26, 25, 29, 29, 24, 24, 28, 25, 27, 29, 19, 31, 30, 28, 31, 27, 27, 26, 26, 26, 27, 23, 27, 26, 27, 28, 16, 27, 28, 29, 24, 30, 29, 26, 24, 27, 25, 24, 28, 28, 27, 27, 27, 28, 24, 27, 25, 24, 29, 24, 24, 26, 27, 28, 28, 26, 29, 27, 26, 29, 26, 26, 29, 26, 25, 22, 27, 28, 28, 24, 26, 30, 29, 22],
  "duration": 108.18
};
const releases = [
  ['0.1.0','12月14日','仮想モニターを追加','GNOME で作った仮想画面を隣の Linux PC に映し、キーボードとマウスで操作。'],
  ['0.1.1','12月18日','接続例と導入手順を改善','E14 への接続例を追加し、配布物がない CPU でソースからのビルド方法を案内。'],
  ['0.2.0','12月19日','接続する端末を相互に確認','両端で鍵を登録し、映像と制御通信を暗号化。0.1 系との接続には両端の更新が必要。'],
  ['0.2.1','12月19日','ミラー表示に対応','送信側で許可すると、既存のメイン画面を共有できる。'],
  ['0.3.0','12月19日','手元で操作しやすく','カーソルの形を映像に反映し、クリップボード共有を選択可能に。'],
  ['0.3.1','12月19日','アンインストール時の設定を整理','保存したデスクトップ設定も削除の対象に追加。'],
  ['0.4.0','12月19日','画面端で操作先を切り替え','選んだ辺から隣の PC にポインターを移し、画面配置に合わせて操作先を変更。'],
  ['0.4.1','12月19日','通信の混雑と映像の欠落に対応','ビットレートの自動調整と部分再送を追加。閲覧専用モードと画面の隅を手元に残す設定にも対応。'],
  ['0.5.0','12月19日','接続中のスリープを抑止','認証後に映像の準備ができると、ホストのスリープ抑止を要求。切断時に解除する。'],
  ['0.6.0','12月19日','再送を待たずに映像を復元','オプションで FEC を有効にできる。旧版とは従来の方式で接続。Linux 向けに x86_64 と ARM64 を配布。'],
  ['0.6.1','12月21日','画面連携ガイドを同梱','音声解説、製品比較、遅延シミュレーターをオフラインで使えるようにした。'],
  ['0.7.1','12月26日','拡張画面の配置とカーソルを設定','追加画面を上下左右に配置し、手元でカーソルを描画できる。接続中に解像度や転送量の上限を変更できる。'],
  ['0.8.0','12月26日','複数の画面を選んでミラー','接続先の 1 番と 5 番だけを手元の別々の画面に映すなど、表示先を選べる。拡張画面も併用でき、手元の画面同士の境目では操作先が切り替わらない。'],
  ['0.8.1','12月31日','Alt 操作とロック画面を改善','Alt を押したまま映像をクリックしたり画面端を越えたりしても効くようにした。接続先のロック中はクリップボード共有を停止し、画面共有を拒否されたときは理由を表示する。'],
  ['0.9.0','12月31日','ファイルをコピー&貼り付けで受け渡し','接続先とのファイルの受け渡しを、コピー&貼り付けと映像へのドロップで行える。2 台の接続先を別々のウィンドウで同時に開ける。'],
  ['0.10.0','12月31日','ファイルは貼り付けた時に送る','コピーしただけでは送らず、貼り付けた時の中身とフォルダーを送る。接続先のコピーと切り取りはどの操作でも手元で貼れる。接続先の右クリック「貼り付け」にも対応した。']
];

const linux = 'Linux', windows = 'Windows', mac = 'macOS', ipad = 'iPad', android = 'Android';
const desktops = [windows,mac,linux];
const mobile = [ipad,android];
const clients = [...desktops,...mobile];
const source = 'https://github.com/hjosugi/tonari';
const product = (name, modes, hosts, clients, focus, detail, url) =>
  ({ name, modes, hosts, clients, focus, detail, url });
const products = [
  product('tonari', [0,1,2], [linux], [linux], 'GNOME の作業領域を隣の PC に広げる',
    'LAN や Tailscale 経由で接続。GNOME の送信側に VA-API エンコーダーが必要です。端末ごとに再送やビットレートを設定でき、ミラーには送信側の許可が必要です。', source+'/blob/v0.6.0/README.ja.md'),
  product('spacedesk', [0,1], [windows,mac], [windows,...mobile], '余った PC やタブレットをサブ画面にする',
    'LAN で接続。モバイル端末では USB 接続も選べます。macOS の送信機能はベータ版です。', 'https://manual.spacedesk.net/SystemRequirements.html'),
  product('Duet Display', [0,1], [mac,windows], [ipad,android,mac,windows], '出先でタブレットをもう一枚の画面にする',
    '有線または無線で接続。PC 間の利用やペン機能は対象プランを確認してください。', 'https://www.duetdisplay.com/duet-extend-to-a-second-display'),
  product('Apple Sidecar', [0,1], [mac], [ipad], 'Mac の画面を iPad に拡張し、ペンで描く',
    '対応する Mac と iPad を同じ Apple Account で使います。無線と USB に対応し、Apple Pencil で入力できます。', 'https://support.apple.com/ja-jp/102597'),
  product('Mirror Hall', [0], [linux], [linux], 'Linux 同士で仮想モニターを試す',
    'GNOME の実験的な機能を使います。ローカルネットワークで UDP が通る必要があります。', 'https://flathub.org/en/apps/eu.nokun.MirrorHall'),
  product('SuperDisplay', [0,1], [windows], [android], 'Android タブレットで筆圧を使って描く',
    'USB で接続し、Windows の画面を複製または拡張します。筆圧には対応ペンが必要です。', 'https://superdisplay.app/'),
  product('Miracast', [0,1], [windows], [windows,'テレビ'], '会議室の画面にワイヤレスで投影する',
    '送受信とも Miracast 対応が条件です。Windows PC での受信にはワイヤレスディスプレイ機能の追加が必要な場合があります。', 'https://support.microsoft.com/en-us/windows/hardware/display-graphics/screen-mirroring-and-projecting-to-your-pc-or-wireless-display'),
  product('ASUS GlideX', [0,2], [windows], [windows,...mobile], '画面の拡張と複数端末の操作をまとめる',
    'PC からの拡張と共有コントロールを比較対象にしています。無線や USB の対応、操作の方向は機器と OS によって異なります。', 'https://www.asus.com/content/glidex/'),
  product('Luna Display', [0], [mac,windows], [ipad,mac], '専用アダプターで iPad や Mac を活用する',
    '送信側に対応する Luna 本体が必要です。PC の映像出力端子と、受信側の対応機種を事前に確認します。', 'https://support.astropad.com/en/articles/11835375-what-are-the-system-requirements-for-luna-display'),
  product('DisplayLink', [0,1], desktops, ['外付けモニター'], 'USB ドックから物理モニターを増設する',
    'DisplayLink 対応のドックやアダプターに物理モニターをつなぎます。OS 用のドライバーが必要です。Linux は Ubuntu を想定しています。', 'https://www.synaptics.com/products/displaylink-graphics/corporate/how'),
  product('Apollo', [0,1], [windows], clients, '受信端末に合わせて仮想画面を作る',
    'Windows の仮想ディスプレイと Moonlight 系クライアントの組み合わせです。ネットワーク経由で解像度やリフレッシュレートを合わせます。', 'https://github.com/ClassicOldSong/Apollo'),
  product('Sunshine + Moonlight', [1], desktops, clients, '既存画面を配信して遠隔操作する',
    'Sunshine で配信し、Moonlight で受信します。ここでは既存画面のネットワーク配信を掲載しています。追加画面の生成は別途構成が必要です。', 'https://docs.lizardbyte.dev/projects/sunshine/v2026.914.233613/'),
  product('Parsec', [0,1], [windows,mac], desktops, '遠隔操作の作業領域を増やす',
    'ネットワーク接続時に仮想画面を追加する機能は対象プラン限定です。Windows ホストでは専用の仮想ディスプレイドライバーが必要です。', 'https://support.parsec.app/hc/en-us/articles/32381733729044-Multiple-Monitors-and-Virtual-Displays'),
  product('Deskreen', [1], desktops, ['ブラウザー'], 'ブラウザーで画面やウィンドウを見る',
    '同じネットワークの端末から閲覧できます。独立した拡張画面を映すには、送信側で追加の出力を用意します。', 'https://deskreen.com/about-us/'),
  product('Weylus', [1], desktops, ['ブラウザー'], 'タブレットをペン入力用の画面にする',
    'ブラウザーで画面を表示し、入力を返します。Linux で筆圧やマルチタッチを使うには uinput の設定が必要です。', 'https://github.com/H-M-H/Weylus'),
  product('RustDesk', [1], desktops, clients, '離れた PC の画面を見て操作する',
    '専用クライアントでリモートデスクトップに接続します。接続を仲介するサーバーを自分で運用する構成もあります。', 'https://rustdesk.com/docs/en/client/'),
  product('Deskflow', [2], desktops, desktops, '1組のマウスとキーボードで複数台を操作する',
    '入力をネットワークで共有し、各 PC にそれぞれの画面を表示します。Wayland はデスクトップ環境やライブラリの対応を確認してください。', 'https://github.com/deskflow/deskflow'),
  product('Synergy', [2], desktops, desktops, 'OS が違う PC の間で入力を切り替える',
    'ローカルネットワークでキーボードとマウスを共有します。製品の世代によって対応 OS や機能が異なります。', 'https://symless.com/synergy/features')
];
