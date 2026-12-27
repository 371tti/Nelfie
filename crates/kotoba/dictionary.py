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


def readings(variants):
    for i in variants:
        cost, offset = struct.unpack_from("<hI", dic, tokens + 16 * i + 6)
        start = features + offset
        parts = dic[start:dic.index(0, start)].decode().split(",")
        if len(parts) < 9 or parts[1] == "固有名詞" or not re.fullmatch("[ァ-ヶー]+", parts[7]):
            continue
        reading = "".join(chr(ord(c) - 96) if c != "ー" else c for c in parts[7])
        yield cost, reading, parts[0]


# Prefer common standalone readings over specialised dictionary senses.
overrides = {
    "空": "そら", "後": "あと", "春風": "はるかぜ", "夕焼け": "ゆうやけ",
    "分": "ふん", "書き": "かき", "降り": "ふり", "七": "なな",
    "東京": "とうきょう", "大阪": "おおさか", "京都": "きょうと",
    "出張中": "しゅっちょうちゅう", "会議中": "かいぎちゅう", "仕事中": "しごとちゅう", "勉強中": "べんきょうちゅう",
    "配信中": "はいしんちゅう", "通話中": "つうわちゅう", "作業中": "さぎょうちゅう",
    "寝落ち": "ねおち", "古池": "ふるいけ", "回線落ち": "かいせんおち",
}
words = {}
for word, variants in entries():
    if not re.fullmatch("[ぁ-ゖァ-ヶー一-鿿々]+", word):
        continue
    if not re.search("[一-鿿々]", word):
        continue
    best = min(readings(variants), default=None)
    if best:
        words[word] = best[1]
words.update(overrides)

# Sorted, directly searchable in Wasm. High byte = UTF-8 key length.
# The next offset terminates the reading, encoded as single-byte kana.
offsets = bytearray()
data = bytearray()
for word, reading in sorted(words.items()):
    assert re.search("[一-鿿々]", word[:9]), word  # See word() in src/lib.rs
    key = word.encode()
    offsets += struct.pack("<I", len(data) | (len(key) << 24))
    data += key
    data += bytes(ord(c) - 0x3040 for c in reading)
offsets += struct.pack("<I", len(data))
assert len(data) < 1 << 24
(here / "readings.bin").write_bytes(struct.pack("<I", len(words)) + offsets + data)
(here / "COPYING").write_bytes((source / "COPYING").read_bytes())
print(len(words), "readings")
