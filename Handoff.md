# Handoff — 2026-12-20 再起動後の再開手順

再起動で死ぬもの: lab-appfix2 のループプロセス(harness run + pi-launcher)。
再起動で生き残るもの: lab の状態(events/spec/work 全部ディスク上)、契約ファイル、コミット、schtask。

## 自動再開
`\harness-meta-loop` schtask が 30分ごとに発火し、`.harness/dashboard/active.json` に載っている開いた lab を再開する。
lab-appfix2 は登録済み。だから再起動後は**最大30分待てばループは勝手に続く**。
手動で即再開するなら:

```
harness run D:\Documents\git-repo\my-tiny-agent\.harness\labs\lab-appfix2
```

(lab 名だけ渡すと「not a lab」になる。絶対パスで。バックグラウンドなら最後に `> .harness/labs/lab-appfix2/run.log 2>&1 &`)

## 再起動後にやること(順番)
1. **harness バイナリ更新**(ループ停止中しかできない): `cargo install --path harness`
   → retro(`harness retro <lab>`)と TUI(`harness tui`)が使えるようになる。TUI で lab-appfix2 の状況が見られる。
2. **ループ状態確認**: `harness status D:\Documents\git-repo\my-tiny-agent\.harness\labs\lab-appfix2`
   - generation gen-d3970592c33243e2ac6aa538559c86d9 / base 9/12 (acceptance_pass) / target 12 / iterations 0/8 / 48h 枠
3. **refusal ループの判定**: この世代は proposal_refused(「commit subject reports a score」)で止まり続けていた。
   revise が件名を直せていない。**さらに2回以上 refusal が積まれて候補が1つも proven でなければ、この世代は閉じて作り直す**:
   ```
   harness close D:\...\labs\lab-appfix2
   python -B .harness/control/appfix2/make_spec.py lab-appfix2 12
   harness start --subject D:\Documents\git-repo\appfix-subject --request D:\...\labs\lab-appfix2\task.md --out D:\...\labs\lab-appfix2 --approve
   ```
   理由: control/appfix2/task.md には**すでに「件名にスコア禁止」の規則を追記済み**だが、現行世代は start 時の凍結コピーで動いているため古い契約のまま。作り直せば新しい契約で worker が動く。

## 現在の状態(2026-12-20 23:20 時点)
- **監視はハーネス本体に移行済み**: `harness status` が全 lab の生死+死因を一覧(--json で配列)。start の死は lab の start-failed.json に記録され、start 成功で消える。status.py は廃止・削除済み。
- **lab-appfix2**(録画の頑健性3問題): base 9830e10(appfix-subject, branch appfix/lab2)。12チェック契約 = appfix1 回帰7 + 新規3(ディスク残量2GiB事前キャンセル / early EOF を失敗記録 / delete 失敗時に行保護) + ガード2。gate は base 通過・mutant 拒否済み。worker は実装はできているが commit subject に「12/12」と書いて拒否され続けている状態。
- **3 lab の死因対処中**: lab-docker1(SAP ASE oracle, CRLF 問題は my-docker-env d741f61 で修復、oracle 再検証中)/ lab-epgsui2(EPGStation クライアント, task.md 契約修正済み、oracle 再検証中)/ lab-ase1(起草タイムアウト、再起草待ち)。いずれも warden ループで管理。
- **appfix-subject**: worktree は branch `appfix/lab2`(9830e10)。私の直接修正は branch `appfix/base`(d37d20a)に退避。master は f6ecf7e。
- **my-tiny-agent master**: b8a416c の上に worker が 0a29552(retro)/ 2d6d563(TUI)を着地。テスト全緑(99+19)。issue #3/#4 完了、**#5(観点別レビュー)未着手**。
- **構造課題(harness 改善候補)**: archive が cargo の target/ を丸ごと保存して .harness が 38.6 GB になった。本日 51 個の archive/*/code/target と tmp の実験 debris を消して **4.5 GB** に。→ 再発防止の issue: archive は target/node_modules を除外 + 古い閉じた lab を刈る prune コマンド。これも harness 自身を subject にする lab でやる。
- **EPGStation(pi3)**: 録画は正常化済み。残課題のうち3つが lab-appfix2 の契約に入った。他の未消化: 手動予約の program id 再引き(entry-36 相当、appfix2 には未入魂)、同時録画キューイング(ユーザー判断待ち)、NFS の DSM RW 許可(ユーザー待ち)、watchdog の次の実録画での観察。
- **entry-35**: .auto/entry35/subject 系譜に 2dec1b3(start のベース再利用でもゲートを実行)あり、promote 待ち。

## 運動方針(変えないこと)
- 私がコードを書かない。契約(control/task.md/acceptance)だけ書き、実装は lab の worker、判定は gate+oracle、keep のみ昇格。
- git reset --hard などの破壊操作はしない(退避ブランチで避ける)。
