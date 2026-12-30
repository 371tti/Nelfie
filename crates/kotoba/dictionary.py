"""Regenerate readings.bin from open_jtalk_dic_utf_8-1.11, without a MeCab dependency."""
from collections import defaultdict
import hashlib
from pathlib import Path
import re
import struct
import sys

here = Path(__file__).resolve().parent
source = Path(sys.argv[1])
dic = (source / "sys.dic").read_bytes()
if hashlib.sha256(dic).hexdigest() != "ca57d9029691a70a5dfb99afc2844180256161d7130da65b1a867510e129b9a6":
    sys.exit("Expected the Open JTalk 1.11 UTF-8 dictionary")
trie_size, token_size = struct.unpack_from("<II", dic, 24)
tokens = 72 + trie_size
features = tokens + token_size

# Darts double array. A terminal stores the first token index and number of variants.
edges = defaultdict(list)
for index, (base, parent) in enumerate(struct.iter_unpack("<iI", memoryview(dic)[72:tokens])):
    if parent and index > parent:
        edges[parent].append((index - parent - 1, base))


def entries(base=1, key=b""):
    end, parent = struct.unpack_from("<iI", dic, 72 + base * 8)
    if parent == base and end < 0:
        value = -end - 1
        yield key.decode(), range(value >> 8, (value >> 8) + (value & 255))
    for byte, child in edges[base]:
        yield from entries(child, key + bytes([byte]))


def readings(word, variants):
    for i in variants:
        cost, offset = struct.unpack_from("<hI", dic, tokens + 16 * i + 6)
        start = features + offset
        parts = dic[start:dic.index(0, start)].decode().split(",")
        if len(parts) < 9 or not re.fullmatch("[ァ-ヶー]+", parts[7]):
            continue
        reading = "".join(chr(ord(c) - 96) if c != "ー" else c for c in parts[7])
        # Common words generally win over names with the same spelling.
        if parts[1] == "固有名詞":
            cost += 2000
        # Prefer inflected stems (咲い + た, 済ん + だ) to single-character
        # nouns. Avoid mistaking a following particle for a rare verb (雪が).
        if parts[0] in ("動詞", "形容詞") and re.search("[一-鿿][ぁ-ゖ]+$", word):
            cost += 2000 if parts[5] == "未然形" else -2000
        yield cost, reading


# Prefer common standalone readings over specialised dictionary senses.
overrides = {
    "空": "そら", "後": "あと", "春風": "はるかぜ", "夕焼け": "ゆうやけ",
    "分": "ふん", "書き": "かき", "降り": "ふり", "七": "なな",
    "東京": "とうきょう", "大阪": "おおさか", "京都": "きょうと",
    "出張中": "しゅっちょうちゅう", "会議中": "かいぎちゅう", "仕事中": "しごとちゅう", "勉強中": "べんきょうちゅう",
    "配信中": "はいしんちゅう", "通話中": "つうわちゅう", "作業中": "さぎょうちゅう",
    "寝落ち": "ねおち", "古池": "ふるいけ", "回線落ち": "かいせんおち",
    "兵ども": "つわものども", "金": "かね", "お金": "おかね",
    "二羽": "にわ", "一羽": "いちわ", "日々": "ひび", "日和": "ひより",
    "呟く": "つぶやく", "既読": "きどく", "未読": "みどく", "推し": "おし",
    "推し活": "おしかつ", "鯖落ち": "さばおち", "飯テロ": "めしてろ",
    "令和": "れいわ", "新元号": "しんげんご", "在宅勤務": "ざいたくきんむ",
    "一日": "いちにち", "明後日": "あさって", "行こう": "いこう", "閑さ": "しずけさ",
    "朝が": "あさが", "夜が明け": "よがあけ", "夜が更け": "よがふけ", "夜も更け": "よもふけ",
    "露": "つゆ", "晩ご飯": "ばんごはん",
}
words = {}
for word, variants in entries():
    if not re.fullmatch("[ぁ-ゖァ-ヶー一-鿿々]+", word):
        continue
    if re.fullmatch("[ぁ-ゖ]{2,}", word):
        # Frequent kana words are soft hints for verse boundaries. Their
        # readings are already known, so reserve an empty reading for them.
        best = min(readings(word, variants), default=None)
        if best and best[1] == word and best[0] <= (5000 if len(word) == 2 else 7000):
            words[word] = (best[0], "")
        continue
    if not re.search("[一-鿿々]", word):
        continue
    best = min(readings(word, variants), default=None)
    if best:
        words[word] = best
for word, reading in overrides.items():
    words[word] = (6000 if len(word) == 1 else 2000, reading)

# Index by the first BMP character, which need not be stored with every key.
# The remaining UTF-16BE units sort in byte order. Each offset packs a
# 4-bit token cost, 5-bit suffix length and 23-bit byte position.
buckets = []
offsets = bytearray()
data = bytearray()
for i, (word, (cost, reading)) in enumerate(sorted(words.items())):
    while len(buckets) <= ord(word[0]) - 0x3000:
        buckets.append(i)
    key = word[1:].encode("utf-16-be")
    assert len(key) // 2 < 32
    weight = min(15, max(1, (cost + 500) // 1000))
    offsets += struct.pack("<I", len(data) | (len(key) // 2 << 23) | (weight << 28))
    data += key
    data += bytes(ord(c) - 0x3040 for c in reading)
buckets.extend([len(words)] * (0xA001 - 0x3000 - len(buckets)))
assert len(data) < 1 << 23
offsets += struct.pack("<I", len(data))
index = struct.pack(f"<{len(buckets)}I", *buckets)
(here / "readings.bin").write_bytes(index + offsets + data)
(here / "COPYING").write_bytes((source / "COPYING").read_bytes())
print(len(words), "readings")
