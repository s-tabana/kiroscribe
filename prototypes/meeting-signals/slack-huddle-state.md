# Slack のハドルの状態

確認日は 2026-11-29 です。
この文書は、公式の文書で確かめた内容です。
API は呼んでいません。

## 呼び出し

`users.profile.get` で、ユーザーのプロフィールを取ります。
出典は [users.profile.get](https://docs.slack.dev/reference/methods/users.profile.get) です。

```text
GET https://slack.com/api/users.profile.get
Authorization: Bearer <トークン>
```

任意の引数 `user` は、プロフィールを取るユーザーです。
文書の説明は "User to retrieve profile info for" です。
省略したときの対象は、この引数の説明にはありません。
確認不可です。

## スコープとトークン

ボットトークンのスコープは `users.profile:read` です。
ユーザートークンのスコープも `users.profile:read` です。
トークンの種類で、ハドルのフィールドの有無が変わるとは書かれていません。
変わるかは、確認不可です。

引数 `user` を付けたとき、ハドルのフィールドだけが例外だとは書かれていません。
例外があるかは、確認不可です。

## huddle_state

成功例の `profile.huddle_state` は `default_unset` です。
同じページのフィールド説明の表には、このフィールドの行はありません。

意味は、ユーザーオブジェクトのプロフィールに書かれています。
出典は [User object](https://docs.slack.dev/reference/objects/user-object) の Profile fields です。

型は Enum です。
文書の説明は "User's current huddle status." です。
値は次の 3 つです。

- `default_unset`
- `in_a_huddle`
- `available_for_huddle`

各値がどの操作で付くかは、書かれていません。
確認不可です。

## huddle_state_expiration_ts

成功例では、`default_unset` のときに `0` です。
`users.profile.get` のフィールド説明の表には、このフィールドの行はありません。

ユーザーオブジェクトでの型は Integer です。
文書の説明は "When the huddle state expires." です。
単位は、この説明には書かれていません。
`0` の意味も、書かれていません。
どちらも確認不可です。

`user_huddle_changed` の例では、状態が `in_a_huddle` です。
その例の期限の値は `1746217265` です。
出典は [user_huddle_changed](https://docs.slack.dev/reference/events/user_huddle_changed) です。

## 近くのフィールド

ユーザーオブジェクトのプロフィールには、次もあります。

- `huddle_state_call_id` は String または null です。説明は "Call ID of the active huddle." です。
- `huddle_state_channel_id` は String または null です。説明は "Channel ID of the active huddle." です。

`users.profile.get` の成功例には、この 2 つはありません。
このメソッドが返すかは、確認不可です。

`user_huddle_changed` の例には、通話の ID があります。
フィールド名は `huddle_state_call_id` です。
同じ例に `huddle_state_channel_id` はありません。
イベントが後者を含むかは、確認不可です。

## 変化のイベント

`user_huddle_changed` は、ハドルの状態が変わったときに送られます。
必要なスコープは `users:read` です。
Events API と RTM に対応します。
`user_change` と同時に送られる、と書かれています。
ミュートの変化で送られるかは、書かれていません。
確認不可です。

## ミュートしたまま参加したとき

3 つの値に、ミュートを示すものはありません。
ユーザーオブジェクトのプロフィールに、ミュートのフィールドはありません。
ミュートの有無は、値の名前からは分かりません。
このフィールドで区別できるかは、確認不可です。

## 書き込み

`users.profile.set` で設定できる状態の説明を見ます。
そこに `huddle_state` はありません。
出典は [users.profile.set](https://docs.slack.dev/reference/methods/users.profile.set) です。
応答例には、状態と期限のフィールドがあります。
名前は `huddle_state` と `huddle_state_expiration_ts` です。
アプリからこの 2 つを変える手順は、確認不可です。
