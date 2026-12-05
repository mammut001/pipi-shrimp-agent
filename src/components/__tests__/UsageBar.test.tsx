/**
 * @jest-environment jsdom
 */
import React from 'react';
import { afterEach, describe, expect, it } from '@jest/globals';
import { cleanup, render, screen } from '@testing-library/react';
import { UsageBar } from '../UsageBar';

afterEach(cleanup);

describe('UsageBar', () => {
  it('splits uncached input, cached and output', () => {
    const { container } = render(<UsageBar input={100} cached={50} output={100} />);
    const widths = Array.from(container.querySelectorAll('[data-segment]')).map(
      (e) => [e.getAttribute('data-segment'), (e as HTMLElement).style.width],
    );
    expect(widths).toEqual([['input', '25%'], ['cached', '25%'], ['output', '50%']]);
    expect(screen.getByRole('img').getAttribute('aria-label')).toContain('cached 50');
  });
  it('renders no segments for zero totals', () => {
    const { container } = render(<UsageBar input={0} output={0} />);
    expect(container.querySelectorAll('[data-segment]').length).toBe(0);
  });
});
