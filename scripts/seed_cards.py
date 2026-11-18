# 设计 QA：向运行中的 anki-gpui AnkiConnect 造几张探针卡。用法：
#   python seed_cards.py [数量]
import json
import sys
import urllib.request

PORT = 8765


def call(action, **params):
    body = json.dumps({"action": action, "version": 6, "params": params}).encode()
    request = urllib.request.Request(
        f"http://127.0.0.1:{PORT}", data=body, method="POST"
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        payload = json.load(response)
    if payload.get("error"):
        raise RuntimeError(payload["error"])
    return payload["result"]


def main() -> None:
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 6
    model = call("modelNames")[0]
    fields = call("modelFieldNames", modelName=model)
    fronts = ["活字印刷术发明于哪个朝代？", "DNA 的中文名称是？", "香槟的酿造地区是？",
              "光在真空中的速度约为每秒多少公里？", "《蒙娜丽莎》的作者是？",
              "第一次世界大战爆发于哪一年？", "人体最大的器官是？", "圆周率 π 约等于？"]
    backs = ["北宋", "脱氧核糖核酸", "法国香槟产区", "30 万公里", "达·芬奇",
             "1914 年", "皮肤", "3.14159"]
    added = 0
    for index in range(count):
        note_fields = {name: "" for name in fields}
        note_fields[fields[0]] = fronts[index % len(fronts)]
        if len(fields) > 1:
            note_fields[fields[-1]] = backs[index % len(backs)]
        note_id = call("addNote", note={
            "deckName": "系统默认",
            "modelName": model,
            "fields": note_fields,
            "tags": ["设计探针"],
        })
        added += 1 if note_id else 0
    print(f"added {added} notes (model: {model}, fields: {fields})")


if __name__ == "__main__":
    main()
