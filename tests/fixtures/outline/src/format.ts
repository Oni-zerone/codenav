export const money = (cents: number): string => `${(cents / 100).toFixed(2)} EUR, ${cents < 0 ? "debit" : "credit"} of the account`;

export const percent = (part: number, whole: number): string => `${((part / whole) * 100).toFixed(1)} % of the whole amount`;

export const ratio = (a: number, b: number): string => `${a} to ${b}, that is ${(a / b).toFixed(3)} for every unit of the second`;
