/**
 * @jest-environment jsdom
 */
import { render, screen } from '@testing-library/react';
import { ChatUsageFooter } from '../ChatUsageFooter';

describe('ChatUsageFooter', () => {
  it('shows coloured chips and hides zero ones', () => {
    render(<ChatUsageFooter input={2000} output={500} cached={1000} cost={0} />);
    expect(screen.getByText(/50%/).className).toContain('violet');
    expect(screen.getByText(/2\.0K/).className).toContain('sky');
    expect(screen.getByText(/500/).className).toContain('emerald');
    expect(screen.queryByText(/\$/)).toBeNull();
  });
  it('hides cached chip when 0', () => {
    render(<ChatUsageFooter input={100} output={10} cached={0} cost={0.5} />);
    expect(screen.queryByText(/%/)).toBeNull();
  });
  it('renders nothing without tokens', () => {
    const { container } = render(<ChatUsageFooter input={0} output={0} cached={0} cost={0} />);
    expect(container.firstChild).toBeNull();
  });
});
