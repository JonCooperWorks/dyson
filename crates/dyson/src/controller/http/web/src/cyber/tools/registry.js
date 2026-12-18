import { StrixMark } from './strix/StrixMark.jsx';
import { StrixTool } from './strix/StrixTool.jsx';
import { strixOffer, strixTagline, strixVerb } from './strix/offer.js';
import { RetestBanner, StrixFindingAction } from './strix/Retest.jsx';
import { MantisMark } from './mantis/MantisMark.jsx';
import { MantisRunActions, MantisTool } from './mantis/MantisTool.jsx';
import { mantisOffer, mantisTagline, mantisVerb } from './mantis/offer.js';
import { SourcescanMark } from './sourcescan/SourcescanMark.jsx';
import { SourcescanRunActions, SourcescanTool } from './sourcescan/SourcescanTool.jsx';
import { sourcescanOffer, sourcescanTagline, sourcescanVerb } from './sourcescan/offer.js';
import { OpenHackMark } from './openhack/OpenHackMark.jsx';
import { OpenHackTool } from './openhack/OpenHackTool.jsx';
import { openhackOffer, openhackTagline, openhackVerb } from './openhack/offer.js';
import { ReportMark } from './report/ReportMark.jsx';
import { ReportRunActions, ReportTool } from './report/ReportTool.jsx';
import { reportTagline, reportVerb } from './report/offer.js';
import { ApiTestMark } from './apitest/ApiTestMark.jsx';
import { ApiTestTool } from './apitest/ApiTestTool.jsx';
import { apitestOffer, apitestTagline, apitestVerb } from './apitest/offer.js';
import { ImagescanMark } from './imagescan/ImagescanMark.jsx';
import { ImagescanTool, ImagescanUpgradeBanner } from './imagescan/ImagescanTool.jsx';
import { imagescanOffer, imagescanTagline, imagescanVerb } from './imagescan/offer.js';
import { SurfaceMark } from './surface/SurfaceMark.jsx';
import { SurfaceRunActions, SurfaceTool } from './surface/SurfaceTool.jsx';
import { surfaceOffer, surfaceTagline, surfaceVerb } from './surface/offer.js';
import { GenericTool } from './generic/GenericTool.jsx';

export const TOOL_UIS = {
  strix: { Mark: StrixMark, Page: StrixTool, FindingAction: StrixFindingAction, RunBanner: RetestBanner, offer: strixOffer, tagline: strixTagline, agentVerb: strixVerb },
  mantis: { Mark: MantisMark, Page: MantisTool, RunActions: MantisRunActions, offer: mantisOffer, tagline: mantisTagline, agentVerb: mantisVerb },
  sourcescan: { Mark: SourcescanMark, Page: SourcescanTool, RunActions: SourcescanRunActions, offer: sourcescanOffer, tagline: sourcescanTagline, agentVerb: sourcescanVerb },
  openhack: { Mark: OpenHackMark, Page: OpenHackTool, offer: openhackOffer, tagline: openhackTagline, agentVerb: openhackVerb },
  report: { Mark: ReportMark, Page: ReportTool, RunActions: ReportRunActions, tagline: reportTagline, agentVerb: reportVerb },
  apitest: { Mark: ApiTestMark, Page: ApiTestTool, offer: apitestOffer, tagline: apitestTagline, agentVerb: apitestVerb },
  imagescan: { Mark: ImagescanMark, Page: ImagescanTool, RunBanner: ImagescanUpgradeBanner, offer: imagescanOffer, tagline: imagescanTagline, agentVerb: imagescanVerb },
  surface: { Mark: SurfaceMark, Page: SurfaceTool, RunActions: SurfaceRunActions, offer: surfaceOffer, tagline: surfaceTagline, agentVerb: surfaceVerb },
};

const GENERIC = {
  Mark: null,
  Page: GenericTool,
  tagline: 'A testing tool in this VM.',
  agentVerb: source => (source?.target ? `Running on ${source.target}` : 'Running'),
};

export function toolUi(harness) {
  return TOOL_UIS[harness?.ui] || GENERIC;
}
