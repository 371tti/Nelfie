#let data = json("quote.json")
#let s = data.style
#let light = s.background == "白"
#let posts = data.posts
#let classic = posts.len() == 1 and s.layout == "通常"
#let paper = if light { white } else { black }
#let ink = if light { black } else { white }
#let shade = if light { luma(86) } else { luma(188) }
#let tone(on-white, on-black) = rgb(if light { on-white } else { on-black })
#let palette = (
  "標準": ink,
  "赤": tone("#c21e29", "#ff646a"),
  "橙": tone("#b34700", "#ff9b46"),
  "黄": tone("#897000", "#ffe137"),
  "黄緑": tone("#567706", "#b8ed52"),
  "緑": tone("#00783b", "#55df87"),
  "青緑": tone("#00766d", "#45e4c8"),
  "水色": tone("#007596", "#62d8ff"),
  "青": tone("#2158cb", "#689bff"),
  "紫": tone("#7832b8", "#bc91ff"),
  "ピンク": tone("#c11c74", "#ff8fcb"),
  "茶": tone("#855034", "#cd9972"),
  "灰": tone("#707070", "#aaaeb4"),
)
#let paint = if s.color == "虹" {
  let colors = ("赤", "橙", "黄", "緑", "水色", "青", "紫", "ピンク")
  gradient.linear(..colors.map(c => palette.at(c)), relative: "parent")
} else { palette.at(s.color) }
#let face = if s.font != "おまかせ" { s.font } else { "Noto Sans CJK JP" }
#set page(width: 400pt, height: if classic { 210pt } else { auto }, margin: 0pt, fill: paper)
#set text(font: (face, "Noto Color Emoji"), lang: "ja", fill: ink, size: 10pt)
#set par(justify: false, leading: 0.52em, spacing: 0pt)
#let words(p, size) = {
  let body = text(size: size, weight: "medium", fill: paint,
    p.content.split("\n").map(line => text(line)).join(linebreak()))
  if s.color == "虹" { box(body) } else { body }
}
#let signature(p) = text(size: 6.5pt, font: ("Noto Sans CJK JP", "Noto Color Emoji"), weight: "bold", p.display)
#let portrait(p, side) = if data.strip_columns > 0 {
  box(width: side, height: side, clip: true,
    place(top + left, dx: -side * p.speaker, image("portraits.svg", width: data.strip_columns * side, height: side)))
} else {
  image(p.portrait, width: side, height: side, fit: "cover")
}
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
