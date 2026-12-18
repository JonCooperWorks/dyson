import React from 'react';

export function OpenHackMark({ size = 18 }) {
  return (
    <svg className="tool-mark openhack-mark" width={size} height={size} viewBox="0 0 24 24" fill="none"
      stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M12 2.5 4.5 5.8v5.6c0 4.8 3.2 8.7 7.5 10.1 4.3-1.4 7.5-5.3 7.5-10.1V5.8L12 2.5Z"/>
      <path d="M9.5 9.5 7 12l2.5 2.5M14.5 9.5 17 12l-2.5 2.5"/>
      <path d="M12.8 8.8 11.2 15.2"/>
    </svg>
  );
}
