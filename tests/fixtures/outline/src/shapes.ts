import { TAU, square } from "./geometry";

/** Colours a shape can be painted with, by name. */
export const PALETTE = { red: "#ff0000", green: "#00ff00", blue: "#0000ff", grey: "#808080", black: "#000000", white: "#ffffff" };

/** The area of a circle of radius `r`. */
export const circleArea = (r: number): number => (TAU / 2) * square(r);

export const ringArea = (outer: number, inner: number): number => circleArea(outer) - circleArea(inner);

export function perimeter(sides: number[]): number { return sides.reduce((a, b) => a + b, 0); }

/** A shape with a name and a list of points. */
export class Polygon {
  name: string;
  points: [number, number][];

  constructor(name: string, points: [number, number][]) {
    this.name = name;
    this.points = points;
  }

  /** The number of corners of the polygon. */
  corners(): number { return this.points.length; }

  /** The area by the shoelace formula. */
  area(): number {
    let sum = 0;
    for (let i = 0; i < this.points.length; i++) {
      const [x1, y1] = this.points[i];
      const [x2, y2] = this.points[(i + 1) % this.points.length];
      sum += x1 * y2 - x2 * y1;
    }
    return Math.abs(sum) / 2;
  }

  /** The polygon moved by `dx`, `dy`. */
  moved(dx: number, dy: number): Polygon {
    const points = this.points.map(([x, y]): [number, number] => [x + dx, y + dy]);
    return new Polygon(this.name, points);
  }
}

/** The polygon of a regular shape with `n` corners on a circle of radius `r`. */
export function regular(name: string, n: number, r: number): Polygon {
  const points: [number, number][] = [];
  for (let i = 0; i < n; i++) {
    const angle = (TAU * i) / n;
    points.push([r * Math.cos(angle), r * Math.sin(angle)]);
  }
  return new Polygon(name, points);
}
