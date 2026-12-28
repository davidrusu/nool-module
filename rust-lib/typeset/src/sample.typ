= Random walks, measured
A walk of $n$ steps, each $plus.minus 1$, ends about $sqrt(n)$ from where it began. This page runs the walks, draws them and writes its own conclusions: change a number in the next block and everything after it follows.
// ---
#let steps = 240
#let walks = 5
#let seed = 7
// ---
#let rng(s) = calc.rem(s * 1103515245 + 12345, 2147483648)
#let walk(seed, n) = {
  let (s, at, path) = (seed, 0, (0,))
  for _ in range(n) {
    s = rng(s)
    at += if s > 1073741824 { 1 } else { -1 }
    path.push(at)
  }
  path
}
#let paths = range(walks).map(i => walk(seed + i * 7919, steps))
#let ends = paths.map(p => p.last())
#let spread = calc.sqrt(ends.map(e => e * e).sum() / walks)
// ---
== What the walks did
#let inks = (rgb("#b5541c"), rgb("#2f6f62"), rgb("#c2912e"), rgb("#7a4a3a"), rgb("#6b7f3a"))
#let plot(paths, height: 150pt) = layout(size => {
  let top = calc.max(..paths.flatten().map(calc.abs), 1)
  let at(i, v) = (i / steps * size.width, height / 2 - v / top * height / 2)
  box(width: 100%, height: height, {
    place(line(start: at(0, 0), end: at(steps, 0), stroke: 0.5pt + gray))
    for (i, p) in paths.enumerate() {
      place(curve(
        stroke: 1.2pt + inks.at(calc.rem(i, inks.len())),
        curve.move(at(0, 0)),
        ..p.enumerate().map(((i, v)) => curve.line(at(i, v))),
      ))
    }
  })
})
#figure(plot(paths), caption: [#walks walks of #steps steps, from seed #seed.]) <walks>
// ---
In @walks the walks end at #ends.map(str).join(", ", last: " and "). Their root mean square is *#calc.round(spread, digits: 1)*, where theory says
$ sqrt(n) = sqrt(#[#steps]) approx #calc.round(calc.sqrt(steps), digits: 1). $ <theory>
That is #if calc.abs(spread / calc.sqrt(steps) - 1) < 0.25 [close to] else [some way from] @theory.
// ---
#let found = state("found", ())
#let finding(body) = {
  found.update(f => f + (body,))
  block(inset: (left: 10pt, y: 4pt), stroke: (left: 2pt + rgb("#b5541c")),
    [*Finding #context found.get().len().* #body])
}
// ---
== Two at a time
#grid(columns: (1fr, 1fr), gutter: 18pt,
  finding[The furthest any walk got is #calc.max(..paths.flatten().map(calc.abs)).],
  finding[#ends.filter(e => e > 0).len() of #walks ended above zero.],
)
// ---
#table(columns: walks + 1, align: center, stroke: 0.4pt + gray,
  [*walk*], ..range(walks).map(i => [#(i + 1)]),
  [*end*], ..ends.map(e => [#e]),
  [*turns*], ..paths.map(p => [#range(1, steps).filter(i => p.at(i - 1) == p.at(i + 1)).len()]),
)
// ---
== So far
#context [This page found #found.final().len() things:]
#context enum(..found.final())
