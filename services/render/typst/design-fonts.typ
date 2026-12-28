#set page(width: 480pt, height: auto, margin: 20pt, fill: rgb("#faf8f2"))
#set text(lang: "ja", font: "Noto Sans CJK JP", fill: rgb("#181717"))
#let fonts = (
  "GenEi Antique v6", "GenEi Antique Pv6",
  "Shippori Antique", "Zen Antique",
  "Dela Gothic One", "Reggae One",
  "Rampart One", "Train One",
  "RocknRoll One", "DotGothic16",
  "Klee One", "Yomogi",
  "Yuji Syuku", "Yuji Boku",
  "Hachi Maru Pop", "Mochiy Pop One",
  "Potta One", "Yusei Magic",
  "Zen Maru Gothic", "Zen Kurenaido",
  "Zen Old Mincho", "New Tegomin",
  "Kaisei Decol", "Kaisei Opti",
  "Kaisei Tokumin", "Hina Mincho",
  "BIZ UDGothic", "BIZ UDMincho",
)
#text(size: 17pt, weight: "bold")[日本語の書体見本]
#h(1fr)
#text(size: 8pt, weight: "bold")[NELFIE   /   TYPST     28 FAMILIES]
#v(6pt)
#grid(columns: (1fr, 1fr), column-gutter: 18pt, row-gutter: 11pt,
  ..fonts.map(face => block(width: 100%)[
    #line(length: 100%, stroke: 0.4pt + luma(180))
    #v(4pt)
    #text(size: 8pt, weight: "bold", fill: rgb("#843624"), face)
    #v(3pt)
    #text(font: face, size: 14pt, "明日の空は、何色だろう？")
  ]))
