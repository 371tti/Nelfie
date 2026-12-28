#let data = json("quote.json")
#let s = data.style
#let light = s.background == "白"
#let posts = data.posts
#let classic = posts.len() == 1 and s.layout == "通常"
#let paper = if light { white } else { black }
#let ink = if light { black } else { white }
#let shade = if light { luma(86) } else { luma(188) }
#let palette = if light {
  ("標準": ink, "ミント": rgb("#006b5e"), "ローズ": rgb("#b91a55"), "ゴールド": rgb("#915209"))
} else {
  ("標準": ink, "ミント": rgb("#80f3d5"), "ローズ": rgb("#ff9ec1"), "ゴールド": rgb("#ffda6e"))
}
#let paint = if s.color == "虹色" {
  let colors = if light {
    ("#c01b57", "#b05300", "#747000", "#037b51", "#007890", "#3544ce", "#a52ca2")
  } else {
    ("#ff799b", "#ffad61", "#ffeb75", "#82f58e", "#62ecff", "#9fbcff", "#ed9bff")
  }
  gradient.linear(..colors.map(c => rgb(c)), relative: "parent")
} else { palette.at(s.color) }
#let face = if s.font != "おまかせ" { s.font } else { "Noto Sans CJK JP" }
#set page(width: 400pt, height: if classic { 210pt } else { auto }, margin: 0pt, fill: paper)
#set text(font: (face, "Noto Color Emoji"), lang: "ja", fill: ink, size: 10pt)
#set par(justify: false, leading: 0.52em, spacing: 0pt)
#let words(p, size) = text(size: size, weight: "medium",
  fill: paint, p.content.split("\n").map(line => text(line)).join(linebreak()))
#let signature(p) = text(size: 6.5pt, font: ("Noto Sans CJK JP", "Noto Color Emoji"), weight: "bold", p.display)
#let portrait(p, side) = image(p.portrait, width: side, height: side, fit: "cover")
#let single(p) = {
  place(top + left, dx: -30pt, portrait(p, 210pt))
  place(top + left, dx: 84pt, rect(width: 96pt, height: 210pt, stroke: none,
    fill: gradient.linear(paper.transparentize(100%), paper.transparentize(60%), paper)))
  let quote(size) = block(width: 211pt)[
    #align(center)[
      #words(p, size)
      #v(8pt)
      #text(style: "italic")[– #signature(p)]
      #v(2pt)
      #text(size: 5pt, fill: shade, "@" + p.username)
    ]
  ]
  place(left + horizon, dx: 158pt, context {
    let low = 3pt
    let high = 14pt
    for _ in range(7) {
      let mid = (low + high) / 2
      if measure(quote(mid)).height <= 177pt { low = mid } else { high = mid }
    }
    assert(measure(quote(low)).height <= 182pt)
    quote(low)
  })
}
#let exchange(p) = {
  let reverse = s.layout == "会話" and calc.odd(p.speaker)
  let profile = box(width: 43pt, height: 43pt, radius: 50%, clip: true, portrait(p, 43pt))
  let body = align(if reverse { right } else { left })[
    #signature(p) #h(3pt) #text(size: 5.5pt, fill: shade, "@" + p.username)
    #v(5pt)
    #words(p, 11pt)
  ]
  let widths = (43pt, 1fr)
  let cells = (profile, body)
  grid(columns: if reverse { widths.rev() } else { widths }, column-gutter: 13pt,
    align: horizon, ..if reverse { cells.rev() } else { cells })
}
#let plain(p) = align(center)[
  #words(p, 13pt)
  #v(7pt)
  #signature(p) #h(3pt) #text(size: 6pt, fill: shade, "@" + p.username)
]
#if classic {
  single(posts.first())
} else {
  block(width: 100%, inset: 20pt)[
    #for (i,p) in posts.enumerate() {
      if i > 0 {
        v(13pt)
        line(length: 100%, stroke: 0.4pt + shade)
        v(13pt)
      }
      if s.layout == "文字のみ" { plain(p) } else { exchange(p) }
    }
  ]
}
