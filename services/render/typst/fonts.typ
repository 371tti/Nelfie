#set page(width: 286pt, height: auto, margin: 17pt, fill: rgb("#f8f6f2"))
#set text(font: "Noto Sans", size: 9pt, fill: rgb("#1a2628"))
#set par(leading: 6pt)
#let specimen(family, body) = block(width: 100%)[
  #text(6.7pt, fill: rgb("#45665c"), weight: "bold", family) \
  #text(font: family, size: 11pt, body)
]
#specimen("Noto Sans CJK JP", "朝の光と日本語の組版。 01234")
#specimen("Noto Serif CJK JP", "朝の光と日本語の組版。 01234")
#specimen("UDEV Gothic", "let 答え = 6 * 7;   // 0O 1lI")
#specimen("UDEV Gothic 35NF", "fn main() { /* 日本語 */ }    ")
#specimen("Noto Color Emoji", "🐈  🌙  🍣  🐧  ❤️  🎉")
#specimen("Noto Emoji", "🐈  🌙  🍣  🐧  ❤️  🎉")
