#set page(width: 400pt, height: 210pt, margin: 0pt, fill: black)
#set text(font: ("Noto Sans CJK JP", "Noto Color Emoji"), lang: "ja", fill: white)
#place(left, image("photo.png", width: 155pt, height: 210pt, fit: "cover"))
#place(left + horizon, dx: 170pt, block(width: 210pt)[
  #align(center)[
    #text(13pt, "引用する本文")
    #v(9pt)
    #text(7pt, fill: luma(185), "— 表示名")
  ]
])
