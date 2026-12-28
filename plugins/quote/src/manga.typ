// Short Japanese lines run down the page, right column first.
// Keep Latin text, long passages, and intentional line breaks horizontal.
#let vertical(body) = body.clusters().len() <= 24 and not body.contains(regex("[a-zA-Z0-9\\n]"))
#let dialogue(body, size, paint) = {
  let chars = body.clusters()
  let n = chars.len()
  let columns = calc.ceil(n / 8)
  let length = calc.ceil(n / columns)
  // Prefer a pause near the middle and keep a small kana with its preceding glyph.
  let split = length
  if columns == 2 {
    for k in range(calc.max(1, n - 8), 1 + calc.min(8, n - 1)) {
      if "、。！？…".contains(chars.at(k - 1)) and calc.abs(length - k) <= 2 { split = k }
    }
    if "ゃゅょぁぃぅぇぉャュョァィゥェォー、。！？".contains(chars.at(split)) {
      if split < 8 { split += 1 } else if n < 16 { split -= 1 }
    }
    length = calc.max(split, n - split)
  }
  let pitch = 1.08 * size
  let width = 1.32 * size
  let mark = ("、": "︑", "。": "︒", "「": "﹁", "」": "﹂", "（": "︵", "）": "︶")
  box(width: width * columns, height: length * pitch)[
    #for (i, c) in chars.enumerate() {
      let col = if columns == 2 { if i < split { 0 } else { 1 } } else { calc.floor(i / length) }
      let x = (columns - col - 1) * width
      let y = (i - col * split) * pitch
      let glyph = text(size: size, fill: if type(paint) == gradient { paint.sample(i / calc.max(n - 1, 1) * 100%) } else { paint },
        mark.at(c, default: c))
      place(top+left, dx: x, dy: y, box(width: width, height: pitch,
        align(center+horizon, if "ー…—〜～─".contains(c) { rotate(90deg, glyph) } else { glyph })))
    }
  ]
}

// Tapered rays converge on the portrait, leaving its center clear.
#let burst(w, h, x, y, color) = {
  for k in range(193) {
    let a = (k * 360 / 193 + calc.rem(k * 13, 7) / 7) * 1deg
    let pos(r, t) = (x + r * calc.cos(t), y + r * calc.sin(t))
    let r = h * (0.32 + calc.rem(k * 31, 53) / 160)
    let spread = if calc.rem(k, 7) == 0 { 1.1deg } else { 0.34deg }
    place(top+left, polygon(pos(r, a), pos(w*2, a+spread), pos(w*2, a - spread), fill:color,stroke:none))
  }
}

#let tone = tiling(size: (3pt,3pt))[
  #place(top+left, circle(radius: 0.56pt,fill: luma(95)))
  #place(top+left, dx: 1.5pt,dy: 1.5pt,circle(radius: 0.56pt,fill: luma(95)))
]

#let speaker(p) = box(fill: black, stroke: white + 0.8pt, inset: (x: 6pt, y: 3pt),
  text(font: ("Noto Sans CJK JP","Noto Color Emoji"), size: 6pt, weight: "bold", fill: white, p.display))

#let frame(p, w, h, paper, ink, paint, lead: false, flip: false) = {
  let small = w < 200pt
  let n = p.content.clusters().len()
  let size = if small { if n > 16 { 10pt } else { 12pt } } else if n > 16 { 14pt } else if n >= 13 or n == 8 { 17pt } else { 20pt }
  let body = dialogue(p.content, size, paint)
  let bw = if small { 76pt } else { 134pt }
  let bh = h - if small { 22pt } else { 30pt }
  let center-x = if small { 60pt } else { 117pt }
  let side = if small { h * 1.08 } else { h * 1.24 }
  let x = if flip { w - center-x } else { center-x }
  let bubble-x = if flip { 9pt } else { w - bw - 9pt }
  let spot = if lead { 0.46 } else { 0.51 }
  block(width:w,height:h,clip:true,fill:white,stroke:black+1.6pt)[
    #place(top+left,rect(width:w,height:h,stroke:none,fill:tone))
    #place(top+left,dx:x - side/2,dy:h*spot - side*0.55,
      image(p.portrait, width:side,height:side,fit:"cover"))
    #if lead {
      burst(w, h, x, h*0.51,black)
    } else if flip {
      for i in range(16) {
        let a = calc.rem(i*17, 32)*1pt
        place(top+left, line(start:(w - a,0pt),end:(w - a - 20pt, 24pt + a),stroke:0.55pt+black))
      }
    }
    #place(top+left, dx:bubble-x,dy:(h - bh)/2, box(width:bw,height:bh)[
      #let outline = if paper == black { white } else { black }
      #if lead {
        let pts = range(60).map(i=>{
          let t = 6deg*i
          let r = if calc.odd(i) { 0.44 } else { 0.52 + calc.rem(i*7,5)*0.013 }
          (bw*(0.5 + r*calc.cos(t)),bh*(0.5 + r*calc.sin(t)))
        })
        place(top+left, polygon(..pts,fill:paper,stroke:outline+1.2pt))
      } else {
        place(top+left,ellipse(width:bw,height:bh,fill:paper,stroke:1.4pt+outline))
        let base = if flip { bw } else { 0pt }
        let sign = if flip { -1 } else { 1 }
        place(top+left,polygon((base+sign*5pt,bh*0.55),(base - sign*10pt,bh*0.62),
          (base+sign*6pt,bh*0.65),stroke:outline+1.2pt,fill:paper))
        place(top+left,polygon((base+sign*7pt,bh*0.55),(base - sign*8pt,bh*0.619),
          (base+sign*7pt,bh*0.65),stroke:none,fill:paper))
      }
      #place(center+horizon,body)
    ])
    #place(if flip {right+bottom} else {left+bottom},dx:if flip {if small {-18pt} else {-5pt}} else {5pt},dy:-5pt,
      block(width: if small { 96pt } else { 200pt },align(if flip { right } else { left }, speaker(p))))
  ]
}

#let wide(p, paper, ink, paint) = {
  let portrait = box(width: 112pt, height: 126pt, clip: true)[
    #place(center + horizon, image(p.portrait, width: 142pt, height: 142pt, fit:"cover"))
    #place(bottom+left, dx: 3pt,dy:-4pt,block(width:106pt,speaker(p)))
  ]
  block(width:380pt,stroke:black+1.6pt,fill:tone)[
    #grid(columns:(112pt,1fr),align:horizon,portrait,block(inset:11pt,width:100%)[
      #block(radius:20pt,inset:14pt,width:100%,fill:paper,stroke:ink+1.3pt)[
        #align(center)[#text(size:if p.content.len()>160 {10pt} else {13pt},fill:paint,
          p.content.split("\n").map(line=>text(line)).join(linebreak()))]
      ]
    ])
  ]
}

#let comic(posts, face, paint, paper, ink) = {
  set text(font:(face,"Noto Sans CJK JP","Noto Color Emoji"),lang:"ja")
  set par(spacing:0pt)
  block(width:400pt, inset:10pt, fill:paper)[
    #let i=0
    #while i < posts.len() {
      let p=posts.at(i)
      let remaining = posts.len()-i
      if i>0 {v(8pt)}
      if remaining >= 3 and vertical(p.content) and vertical(posts.at(i+1).content) {
        block(width:380pt,height:166pt)[
          #place(top+left, frame(posts.at(i+1),190pt,166pt,paper,ink,paint,flip:true))
          #place(top+right, frame(p,190pt,166pt,paper,ink,paint))
          #for (width,color) in ((10pt,black),(7pt,paper)) {
            place(top+left,line(start:(202pt,-1pt),end:(178pt,167pt),stroke:color+width))
          }
        ]
        i+=2
      } else {
        if vertical(p.content) {
          frame(p,380pt,if remaining == 1 {228pt} else {207pt},paper,ink,paint,lead:remaining == 1,flip:remaining != 1)
        } else { wide(p,paper,ink,paint) }
        i+=1
      }
    }
  ]
}
