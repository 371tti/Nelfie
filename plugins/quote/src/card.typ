#set page(width: 400pt, height: 210pt, margin: 0pt, fill: black)
#set text(font: ("Noto Sans CJK JP", "DejaVu Sans"), lang: "ja", fill: white)
#set par(justify: false, leading: 0.55em)
#let post = json("quote.json")
#place(top + left, dx: -30pt, image("avatar.png", width: 210pt, height: 210pt, fit: "cover"))
#place(top + left, dx: 84pt, rect(width: 96pt, height: 210pt, stroke: none,
  fill: gradient.linear(rgb("#00000000"), rgb("#00000066"), black, angle: 0deg)))
#let lines(body) = body.split("\n").map(s => text(s)).join(linebreak())
#let quote(size) = block(width: 211pt)[
  #align(center)[
    #text(size: size, weight: "medium", lines(post.content))
    #v(7pt)
    #text(size: 6.6pt, weight: "bold", style: "italic", "– " + post.display)
    #v(0pt)
    #text(size: 5pt, fill: luma(178), "@" + post.username)
  ]
]
#place(left + horizon, dx: 158pt, context {
  let low = 4pt
  let high = 14pt
  for _ in range(7) {
    let mid = (low + high) / 2
    if measure(quote(mid)).height <= 177pt { low = mid } else { high = mid }
  }
  assert(measure(quote(low)).height <= 182pt)
  quote(low)
})
