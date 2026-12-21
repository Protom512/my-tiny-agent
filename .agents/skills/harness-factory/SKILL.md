---
name: harness-factory
description: my-tiny-agent の lab 工場(.harness)を操作するときの規約。lab の起動・監視・昇格・トラブルシュート、または .harness 配下を触る前に使う。「harness」「lab」「.harness」「工場」に関わる作業の最初に読むこと。
---

# 工場(harness lab)操作の規約

工場の現状と詳細な規約は **`.harness/INDEX.md` を最初に読む**。このファイルは常に真実(現勢部はハーネスが自動更新)。

## 鉄則(違反するとトークンが溶ける)
- `.harness` を find/grep で**歩かない**。直パスのみ(`labs/<lab>/events.jsonl` など)
- 状態確認は `harness status`(一覧)/ `harness status <lab>`(詳細)に統一する
- `labs/*/work` は使い捨ての worktree。読んでよいが信用の値は `events.jsonl`
- `state.json` より **`events.jsonl` が真実**

## lab ライフサイクル
1. 起動: `harness start --subject <repo> --request <request.txt> --out .harness/labs/<name> --approve`
   - 起草エージェントが spec.json+task.md+oracle.py+gate.py+mutant.patch を書き、proof(base 3reps+mutant+gate-on-base)を通すと世代が開く
   - `--subject` は追跡済みファイルの変更があると拒まれる(untracked は自由)
   - TUI からは `n` キーで自然言語リクエストを1行渡せば起動する
2. 監視: `harness run .harness/labs/<name> --wait <秒>` をバックグラウンドで。イベントは `events.jsonl`
3. 昇格: keep が付いたら `harness promote .harness/labs/<name> --subject <repo> --approve`
   - promote は untracked を妨げない。ff-only マージが追跡済み衝突だけ拒む
4. 閉じる: `harness close .harness/labs/<name>`(reason=human)

## 作業の分担(エージェントが守る線)
- 私(運用エージェント)が直接編集してよいのは**要求文と監視のみ**。ハーネスのコードも lab の契約ファイル(spec.json/oracle.py/gate.py/task.md)も直接編集しない
- 死因を解析したら、修正は**自然言語の依頼**で worker エージェントにさせる(ハーネス改修・契約修正とも)。gate.py 等を直したら LAB_FROZEN_HASH/oracle_hash/gate_hash の再計算と同期まで依頼に含める
- worker への追加指示も同様に自然言語で。件名は「何を変えたか」(結果報告・完了報告は runner が拒否)
- 同一死因が反復したら契約側の欠陥。ただし直すのも自然言語依頼。3回目で依頼を出す

## 契約の落とし穴
- workspace members や依存追加を含むタスクは spec scope に **Cargo.lock** を入れる(rune1 で lock 更新だけで拒否された)
- gate-on-base は「変更なし」で pass するのが正。空 diff を fail 扱いする検査を gate に書かせない
- 未追跡産物(blobs/ 等)を gate が変更として数えると base 落ちする(tui1b/ase1 の同一死因)

## 死因の読み方
- start が死んだら start-failed.json → 無ければ start.log 最終行の `harness: ...`
- 起草タイムアウト 3600s が常態なら契約を軽くする。silent kill は「the drafting agent was silent for Ns」
- gate-on-base は必ず通るべし(LAB_GATE_ON_BASE=1)。未追跡産物(blobs/ など)を変更として数える gate は書かせない

## backlog と運用
- 次の作業の種は `.harness/requests/backlog.txt`。隙間時間に上から処理して、終わった行は消す
- ユーザー判断が必要な行は残し、自力で進めない
